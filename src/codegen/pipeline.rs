// Copyright 2026 The ik8b Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Top-level compiler pipeline orchestration from parsed AST to symbolic instructions.

use super::*;
use super::model::InterruptBinding;
use crate::parser::{Expr, Stmt};
use crate::vectors::device_vectors;
use std::collections::{HashMap, HashSet, VecDeque};

impl CodeGenerator {
    /// Clears compilation products while preserving target configuration.
    pub(super) fn reset_for_compile(&mut self) {
        self.instructions.clear();
        self.sram_free_ptr = self.sram_start;
        self.eeprom_free_ptr = 0;
        self.eeprom_image.clear();
        self.warnings.clear();
    }

    /// Validates interrupt declarations and maps them to vector-table labels.
    pub(super) fn collect_interrupt_bindings(
        &self,
        ast: &[ASTNode],
    ) -> Result<Vec<InterruptBinding>, String> {
        let mut bindings = Vec::new();
        for node in ast {
            let ASTNode::Isr { vector, .. } = node else {
                continue;
            };
            let index = vector_index(&self.device_name, vector).ok_or_else(|| {
                format!(
                    "Interrupt Error: device '{}' has no interrupt vector '{}'. Use a vector name supported by this device (per its datasheet), or a numeric index within range.",
                    self.device_name, vector
                )
            })?;
            if index == 0 {
                return Err(format!(
                    "Interrupt Error: 'isr {}' targets RESET (vector 0). RESET is reserved for startup and cannot be bound as an ISR.",
                    vector
                ));
            }
            if bindings.iter().any(|binding: &InterruptBinding| binding.index == index) {
                return Err(format!(
                    "Interrupt Error: duplicate ISR binding for vector index {} on device '{}'.",
                    index, self.device_name
                ));
            }
            bindings.push(InterruptBinding {
                index,
                label: format!("__isr_{}", vector),
            });
        }
        Ok(bindings)
    }

    /// Emits one vector-table slot using the instruction width the device's
    /// vector table actually has: parts with 8 KB of flash or less use 1-word
    /// RJMP vectors (they have no JMP instruction, and a 12-bit relative jump
    /// reaches the whole flash), larger parts use the fixed 2-word JMP.
    pub(super) fn emit_vector_jump(&mut self, label: &str) {
        let small_flash = crate::devices::lookup_device(&self.device_name)
            .map(|d| d.flash_size <= 8192)
            .unwrap_or(false);
        if self.target_core == TargetCore::AVRrc || small_flash {
            self.emit(Pass1Inst::RJumpL(label.to_string()));
        } else {
            self.emit(Pass1Inst::JmpAbsL(label.to_string()));
        }
    }

    /// Emits the reset stack-pointer initialisation (SP = RAMEND through r16).
    /// Modern cores reset SP to RAMEND in hardware, but classic AT90S parts
    /// reset it to 0, so every image sets it explicitly — SPL/SPH sit at I/O
    /// 0x3D/0x3E on every AVR core family. SPH is written only when RAMEND
    /// needs more than eight bits; parts with no SRAM (hardware stack) skip it.
    fn emit_sp_init(&mut self) {
        let Some(dev) = crate::devices::lookup_device(&self.device_name) else {
            return;
        };
        if dev.sram_size == 0 {
            return;
        }
        let ramend = dev.sram_start as u32 + dev.sram_size - 1;
        let lo = (ramend & 0xFF) as u16;
        self.emit(Pass1Inst::Op(0xE000 | ((lo & 0xF0) << 4) | (lo & 0x0F))); // LDI r16, lo(RAMEND)
        self.emit(Pass1Inst::Op(0xBF0D)); // OUT SPL (0x3D), r16
        if ramend > 0xFF {
            let hi = ((ramend >> 8) & 0xFF) as u16;
            self.emit(Pass1Inst::Op(0xE000 | ((hi & 0xF0) << 4) | (hi & 0x0F))); // LDI r16, hi(RAMEND)
            self.emit(Pass1Inst::Op(0xBF0E)); // OUT SPH (0x3E), r16
        }
    }

    /// Emits the startup data initialisation: establishes the zero register and
    /// clears the statically allocated SRAM region `[sram_start, sram_free_ptr)`
    /// (the equivalent of crt0 clearing `.bss`). With `zero_all_sram` set, the
    /// whole SRAM up to RAMEND is cleared instead, for programs that use
    /// fixed-address memory outside the compiler's region and expect it zeroed.
    fn emit_clear_sram(&mut self) {
        let Some(dev) = crate::devices::lookup_device(&self.device_name) else {
            return;
        };
        let rc = self.target_core == TargetCore::AVRrc;
        let eor = |rd: u16| 0x2400 | ((rd & 0x10) << 5) | ((rd & 0x10) << 4) | ((rd & 0x0F) << 4) | (rd & 0x0F);
        let zero: u16 = if rc { 16 } else { 1 };
        self.emit(Pass1Inst::Op(eor(zero))); // clr <zero>
        if dev.sram_size == 0 {
            return;
        }
        let start = self.sram_start as u32;
        let end = if self.zero_all_sram {
            dev.sram_start as u32 + dev.sram_size
        } else {
            self.sram_free_ptr as u32
        };
        if end <= start {
            return;
        }
        let count = end - start;
        let ldi = |rd: u16, k: u16| 0xE000 | ((k & 0xF0) << 4) | (((rd - 16) & 0x0F) << 4) | (k & 0x0F);
        self.emit(Pass1Inst::Op(ldi(26, (start & 0xFF) as u16))); // XL
        self.emit(Pass1Inst::Op(ldi(27, ((start >> 8) & 0xFF) as u16))); // XH
        if count <= 256 {
            // loop: st X+, zero ; dec r24 ; brne loop
            self.emit(Pass1Inst::Op(ldi(24, (count & 0xFF) as u16)));
            self.emit(Pass1Inst::Op(0x920D | (zero << 4)));
            self.emit(Pass1Inst::Op(0x958A)); // dec r24
            self.emit(Pass1Inst::Op(0xF7E9)); // brne -3
        } else {
            // loop: st X+, zero ; cpi r26, lo(end) ; cpc r27, r24 ; brne loop
            let lo_e = (end & 0xFF) as u16;
            let hi_e = ((end >> 8) & 0xFF) as u16;
            self.emit(Pass1Inst::Op(ldi(24, hi_e)));
            self.emit(Pass1Inst::Op(0x920D | (zero << 4)));
            self.emit(Pass1Inst::Op(0x3000 | ((lo_e & 0xF0) << 4) | (10 << 4) | (lo_e & 0x0F))); // cpi r26
            self.emit(Pass1Inst::Op(0x0400 | (1 << 9) | (1 << 8) | (11 << 4) | 8)); // cpc r27, r24
            self.emit(Pass1Inst::Op(0xF7E1)); // brne -4
        }
    }

    /// Emits reset/interrupt vectors plus the startup trampoline.
    pub(super) fn emit_startup(&mut self, bindings: &[InterruptBinding]) {
        if let Some(total_slots) = vector_slot_count(&self.device_name) {
            let mut needs_default_isr = false;

            self.emit_vector_jump("__start");
            for slot in 1..total_slots {
                if let Some(binding) = bindings.iter().find(|binding| binding.index as usize == slot)
                {
                    self.emit_vector_jump(&binding.label);
                } else {
                    self.emit_vector_jump("__default_isr");
                    needs_default_isr = true;
                }
            }

            self.emit(Pass1Inst::Label("__start".to_string()));
            self.emit_sp_init();
            self.emit_clear_sram();
            self.emit(Pass1Inst::RCallL("@main".to_string()));
            self.emit(Pass1Inst::Op(0xFFFF));
            if needs_default_isr {
                self.emit(Pass1Inst::Label("__default_isr".to_string()));
                self.emit(Pass1Inst::Op(0x9518)); // RETI
            }
        } else {
            self.emit_sp_init();
            self.emit_clear_sram();
            self.emit(Pass1Inst::RCallL("@main".to_string()));
            self.emit(Pass1Inst::Op(0xFFFF));
        }
    }

    /// Computes the callable frontier rooted at `@main` and all ISR bodies.
    pub(super) fn compute_reachable_functions(&self, ast: &[ASTNode]) -> HashSet<String> {
        reachable_functions(ast)
    }

    /// Rejects hardware constants that alias compiler-owned SRAM.
    pub(super) fn validate_hardware_aliases(&self, ast: &[ASTNode]) -> Result<(), String> {
        for node in ast {
            let ASTNode::Const { name, value, .. } = node else {
                continue;
            };
            if !name.starts_with('%') {
                continue;
            }
            let addr = *value as u16;
            if addr >= self.sram_start && addr < self.sram_free_ptr {
                return Err(format!(
                    "Memory Error: Hardware conflict: Constant '{}' points to address 0x{:04X}, which overlaps with the compiler-allocated SRAM variable space [0x{:04X}, 0x{:04X})",
                    name, addr, self.sram_start, self.sram_free_ptr
                ));
            }
        }
        Ok(())
    }

    /// Full backend pipeline from parsed AST to pass-1 symbolic instructions.
    pub fn compile(&mut self, ast: &[ASTNode]) -> Result<Vec<Pass1Inst>, String> {
        self.reset_for_compile();
        let ast = ast.to_vec();

        // Collect named constant / hardware-register addresses (name without `%`).
        let mut consts: HashMap<String, u16> = HashMap::new();
        for node in &ast {
            if let ASTNode::Const { name, value, .. } = node {
                let key = name.strip_prefix('%').unwrap_or(name).to_string();
                consts.insert(key, *value as u16);
            }
        }

        let interrupt_bindings = self.collect_interrupt_bindings(&ast)?;

        let reachable = self.compute_reachable_functions(&ast);

        // Lower only the reachable functions (type inference still has full context via
        // ProgramInfo, which is built from the whole AST), then optimize each.
        let (lowered, eeprom_image) = build_ast::lower_program_full(&ast, &reachable, &mut self.warnings)?;
        if !eeprom_image.is_empty() {
            if matches!(self.target_core, TargetCore::AVRxt | TargetCore::AVRxm | TargetCore::AVRrc) {
                return Err("Memory Error: EEPROM variables are not supported on AVRxt/AVRxm/AVRrc architecture cores".to_string());
            }
            if let Some(dev) = crate::devices::lookup_device(&self.device_name) {
                if eeprom_image.len() as u32 > dev.eeprom_size {
                    return Err(format!(
                        "Memory Error: EEPROM variables need {} bytes; '{}' has {} bytes of EEPROM",
                        eeprom_image.len(),
                        dev.name,
                        dev.eeprom_size
                    ));
                }
            }
        }
        let ir_funcs: HashMap<String, function::IrFunction> = mid::run_program(lowered);

        // Allocate RAM string literals (`$str:`) in SRAM (initialized by @main at startup),
        // and collect flash-resident strings (`$fstr:`) for emission into the flash image
        // (read on demand via LPM, never copied to SRAM). Scan functions in a deterministic
        // (sorted) order so the resulting layout — and the whole build — is reproducible.
        let mut str_data: HashMap<String, u16> = HashMap::new();
        let mut flash_strings: Vec<String> = Vec::new();
        let mut sram_cursor = self.sram_start;
        // EEPROM variables occupy the start of the EEPROM, as laid out above.
        let mut eeprom_cursor = eeprom_image.len() as u16;
        self.eeprom_image = eeprom_image;
        // File-scope RAM variables first, in declaration order, whether or not
        // anything still references them after optimization (their addresses
        // then do not depend on the optimization level).
        for node in &ast {
            if let ASTNode::Global { decl: Stmt::VarDecl { name, ty, .. }, .. } = node {
                if !ty.starts_with("flash ") {
                    let sym = build_ast::global_symbol(name, ty);
                    if !str_data.contains_key(&sym) {
                        let size = build_ast::decl_byte_size(ty).max(1);
                        str_data.insert(sym, sram_cursor);
                        sram_cursor += size;
                    }
                }
            }
        }
        let mut fn_names: Vec<&String> = ir_funcs.keys().collect();
        fn_names.sort();
        for fname in fn_names {
            let f = &ir_funcs[fname];
            for b in f.blocks() {
                for &inst in f.block_insts(b) {
                    if let function::InstData::SymbolAddr(name) = f.inst_data(inst) {
                        if let Some(content) = name.strip_prefix("$str:") {
                            if !str_data.contains_key(name) {
                                str_data.insert(name.clone(), sram_cursor);
                                sram_cursor += content.chars().count() as u16 + 1;
                            }
                        } else if let Some(addr) = build_ast::eeprom_symbol_addr(name) {
                            str_data.insert(name.clone(), addr);
                        } else if (name.starts_with("$fstr:") || name.starts_with("$fdata:"))
                            && !flash_strings.contains(name)
                        {
                            flash_strings.push(name.clone());
                        }
                    }
                }
            }
        }

        // Emit @main first, then the rest, each in a disjoint SRAM region. The `bool` marks
        // ISR functions, which get an interrupt-safe prologue/epilogue and return via RETI.
        let mut order: Vec<(String, bool)> = Vec::new();
        if reachable.contains("@main") {
            order.push(("@main".to_string(), false));
        }
        for node in &ast {
            if let ASTNode::Func { name, .. } = node {
                if name != "@main" && reachable.contains(name) && ir_funcs.contains_key(name) {
                    order.push((name.clone(), false));
                }
            }
        }
        for node in &ast {
            if let ASTNode::Isr { vector, .. } = node {
                order.push((format!("__isr_{}", vector), true));
            }
        }

        // Return-address bytes a CALL leaves on the stack; the callee needs this
        // to locate stack-passed arguments above the frame. Parts with more than
        // 128 KB of flash (ATmega2560/2561, the larger XMEGAs) have a 22-bit PC
        // and push three bytes; every other part pushes two.
        let ret_addr_bytes = match crate::devices::lookup_device(&self.device_name) {
            Some(dev) if dev.flash_size > 128 * 1024 => 3u8,
            _ => 2u8,
        };

        // Compile the whole program: callees first, each publishing the registers it
        // overwrites. (name, is_isr, sram_used, insts) streams feed identical-code folding.
        let program = backend::compile_program(
            &ir_funcs,
            &order,
            self.target_core,
            sram_cursor,
            eeprom_cursor,
            &consts,
            &str_data,
            ret_addr_bytes,
            crate::devices::eeprom_regs(&self.device_name),
        )?;
        sram_cursor = program.sram_end;
        eeprom_cursor = program.eeprom_end;
        self.regs_used = program.regs_used;
        self.spills = program.spills;
        self.listing = program.listing;
        let fn_streams = program.streams;
        let _ = &mut eeprom_cursor;

        // Identical-code folding (ICF): functions whose emitted bodies are byte-for-byte
        // identical (modulo their own unique labels) are merged — one copy is kept and the
        // others' callers are redirected to it. See `fold_identical_functions` for the
        // safety preconditions.
        let (dropped, rename) = fold_identical_functions(&fn_streams);
        for (name, _is_isr, _sram, insts) in &fn_streams {
            if dropped.contains(name) {
                continue;
            }
            for inst in insts {
                self.emit(rename_label_refs(inst, &rename));
            }
        }

        // Emit fixed-point runtime routines if any function calls them.
        let uses_fmul = ir_funcs.values().any(|f| {
            f.blocks().any(|b| {
                f.block_insts(b).iter().any(|&i| {
                    matches!(
                        f.inst_data(i),
                        function::InstData::Call { callee, .. }
                        if callee == "@__fmul16"
                    )
                })
            })
        });
        let uses_fdiv = ir_funcs.values().any(|f| {
            f.blocks().any(|b| {
                f.block_insts(b).iter().any(|&i| {
                    matches!(
                        f.inst_data(i),
                        function::InstData::Call { callee, .. }
                        if callee == "@__fdiv16"
                    )
                })
            })
        });
        if (uses_fmul || uses_fdiv) && self.target_core == TargetCore::AVRrc {
            return Err(
                "Memory Error: fixed-point runtime is not supported on AVRrc architecture cores"
                    .to_string(),
            );
        }
        if uses_fmul && !self.target_core.supports_mul() {
            return Err(
                "Memory Error: fixed-point multiply requires a hardware multiplier".to_string(),
            );
        }
        if uses_fmul || uses_fdiv {
            for inst in mrt::fixed_point_runtime() {
                self.emit(inst);
            }
        }

        // Flash data section: emit each flash-resident string's bytes (NUL-terminated, packed
        // two-per-word little-endian) behind a label that the LPM byte address resolves to.
        // `flash str` data and flash arrays live here, not in SRAM. The section is placed
        // right after the startup code (which never falls through into it), at the low end
        // of the image like avr-gcc's .progmem: data pointers are 16 bits and LPM reads
        // through Z alone, so the data must lie in the first 64 KB of flash however large
        // the code grows (on parts with more flash, code placed after it can extend past
        // 64 KB, where CALL/JMP still reach).
        let body_so_far = std::mem::take(&mut self.instructions);
        for name in &flash_strings {
            self.emit(Pass1Inst::Label(name.clone()));
            let bytes: Vec<u8> = if name.starts_with("$fdata:") {
                // `$fdata:<fn>:<var>:<hex bytes>`: a flash array's contents.
                let hex = name.rsplit(':').next().unwrap_or("");
                (0..hex.len() / 2)
                    .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap_or(0))
                    .collect()
            } else {
                let content = name.strip_prefix("$fstr:").unwrap_or(name);
                let mut b: Vec<u8> = content.chars().map(|c| c as u8).collect();
                b.push(0);
                b
            };
            for pair in bytes.chunks(2) {
                let lo = pair[0] as u16;
                let hi = *pair.get(1).unwrap_or(&0) as u16;
                self.emit(Pass1Inst::DataWord(lo | (hi << 8)));
            }
        }
        let flash_data = std::mem::replace(&mut self.instructions, body_so_far);

        for name in &program.runtime {
            for inst in mrt::emit(name) {
                self.emit(inst);
            }
        }

        self.sram_free_ptr = sram_cursor;
        self.eeprom_free_ptr = eeprom_cursor;

        // Startup code goes first in the image but is generated last, once the
        // static data size is known.
        let body = std::mem::take(&mut self.instructions);
        self.emit_startup(&interrupt_bindings);
        self.instructions.extend(flash_data);
        self.instructions.extend(body);
        self.validate_hardware_aliases(&ast)?;

        // Refuse layouts with no headroom for the call stack. The stack grows down from
        // RAMEND; if static SRAM data fills (almost) all of SRAM, the first calls silently
        // clobber that data. Turn that into a clear compile error instead of corruption.
        if let Some(dev) = crate::devices::lookup_device(&self.device_name) {
            if dev.sram_size > 0 {
                const MIN_STACK_BYTES: u32 = 32;
                let used = sram_cursor.saturating_sub(self.sram_start) as u32;
                if used + MIN_STACK_BYTES > dev.sram_size {
                    return Err(format!(
                        "Memory Error: static SRAM data ({} B) leaves under {} B for the call stack on '{}' ({} B SRAM). Move large constant tables to flash (e.g. `flash str`) or target a device with more SRAM.",
                        used, MIN_STACK_BYTES, self.device_name, dev.sram_size
                    ));
                }
            }
        }

        Ok(self.instructions.clone())
    }
}

/// Computes the callable frontier rooted at `@main` and all ISR bodies. Shared by
/// the HEX build and `--emit ir` so both lower exactly the same set of functions
/// (unreachable std helpers may reference constants undefined for the target, so
/// lowering everything would spuriously fail).
pub(super) fn reachable_functions(ast: &[ASTNode]) -> HashSet<String> {
    let mut call_map: HashMap<String, HashSet<String>> = HashMap::new();
    for node in ast {
        if let ASTNode::Func { name, body, .. } = node {
            let mut calls = HashSet::new();
            for stmt in body {
                collect_calls_stmt(stmt, &mut calls);
            }
            call_map.entry(name.clone()).or_default().extend(calls);
        }
    }
    // File-scope initializers (`&@handler`) run as `@main` starts.
    for node in ast {
        if let ASTNode::Global { decl, .. } = node {
            let mut calls = HashSet::new();
            collect_calls_stmt(decl, &mut calls);
            call_map.entry("@main".to_string()).or_default().extend(calls);
        }
    }

    let mut reachable = HashSet::new();
    let mut queue = VecDeque::new();
    reachable.insert("@main".to_string());
    queue.push_back("@main".to_string());

    for node in ast {
        if let ASTNode::Isr { vector, body } = node {
            // The ISR itself is a root: it is reached by the hardware vector table, not
            // by any call, so seed it (and everything it calls) into the frontier.
            reachable.insert(format!("__isr_{}", vector));
            let mut calls = HashSet::new();
            for stmt in body {
                collect_calls_stmt(stmt, &mut calls);
            }
            for call in calls {
                if reachable.insert(call.clone()) {
                    queue.push_back(call);
                }
            }
        }
    }

    while let Some(current) = queue.pop_front() {
        if let Some(calls) = call_map.get(&current) {
            for call in calls {
                if reachable.insert(call.clone()) {
                    queue.push_back(call.clone());
                }
            }
        }
    }

    reachable
}

fn collect_calls_stmt(stmt: &Stmt, out: &mut HashSet<String>) {
    match stmt {
        Stmt::VarDecl { expr, .. } => collect_calls_expr(expr, out),
        Stmt::Assign { expr, target, .. } => {
            collect_calls_expr(target, out);
            collect_calls_expr(expr, out);
        }
        Stmt::LoopInfinite { body } => collect_calls_stmts(body, out),
        Stmt::LoopRange {
            start, end, body, ..
        } => {
            collect_calls_expr(start, out);
            collect_calls_expr(end, out);
            collect_calls_stmts(body, out);
        }
        Stmt::Conditional {
            cond,
            then_block,
            else_block,
        } => {
            collect_calls_expr(cond, out);
            collect_calls_stmts(then_block, out);
            if let Some(block) = else_block {
                collect_calls_stmts(block, out);
            }
        }
        Stmt::Switch {
            expr,
            cases,
            default,
        } => {
            collect_calls_expr(expr, out);
            for (case_expr, body) in cases {
                collect_calls_expr(case_expr, out);
                collect_calls_stmts(body, out);
            }
            if let Some(body) = default {
                collect_calls_stmts(body, out);
            }
        }
        Stmt::Return { val } => {
            if let Some(expr) = val {
                collect_calls_expr(expr, out);
            }
        }
        Stmt::ExprStmt { expr } => collect_calls_expr(expr, out),
        Stmt::Line(_) => {}
    }
}

fn collect_calls_stmts(stmts: &[Stmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        collect_calls_stmt(stmt, out);
    }
}

fn collect_calls_expr(expr: &Expr, out: &mut HashSet<String>) {
    match expr {
        Expr::AddrOf(inner) => {
            if let Expr::VarRef(name) = inner.as_ref() {
                if name.starts_with('@') {
                    out.insert(name.clone());
                }
            }
            collect_calls_expr(inner, out);
        }
        Expr::Deref(inner) | Expr::UnaryOp { expr: inner, .. } => collect_calls_expr(inner, out),
        Expr::BinOp { left, right, .. } => {
            collect_calls_expr(left, out);
            collect_calls_expr(right, out);
        }
        Expr::Call { name, args } => {
            out.insert(name.clone());
            for arg in args {
                collect_calls_expr(arg, out);
            }
        }
        Expr::Literal(_) | Expr::FloatLiteral(_) | Expr::StringLit(_) | Expr::VarRef(_) => {}
    }
}

fn vector_slot_count(device: &str) -> Option<usize> {
    device_vectors(device).map(|vectors| vectors.len())
}

fn vector_index(device: &str, vector: &str) -> Option<u8> {
    device_vectors(device)?
        .iter()
        .position(|names| names.iter().any(|name| *name == vector))
        .map(|idx| idx as u8)
}

// -------------------------------------------------------------------------------------------------
// Identical-code folding (ICF)
// -------------------------------------------------------------------------------------------------

/// Computes which functions to drop and how to redirect their callers, by detecting functions
/// whose emitted streams are structurally identical.
///
/// A function is eligible only when it is an ordinary direct-call target:
/// - not `@main`, not an ISR, not a compiler runtime (`@__*`) or vector helper (`__isr_*`);
/// - not address-taken — folding two functions would make `&@a == &@b`, so any function whose
///   pointer is loaded (`FnAddr16`) is left untouched to preserve pointer identity;
/// - using no static SRAM (`sram_used == 0`) — a function with stack slots/spills bakes its
///   own absolute frame addresses into its code, so "identical" copies are not interchangeable.
///
/// Returns `(dropped, rename)`: the set of dropped function labels, and a map from each dropped
/// label to the canonical label that survives. The first eligible function (in emission order)
/// with a given signature becomes the canonical one, so the result is deterministic.
fn fold_identical_functions(
    streams: &[(String, bool, u16, Vec<Pass1Inst>)],
) -> (HashSet<String>, HashMap<String, String>) {
    // Any function whose address is taken must keep a unique address.
    let mut address_taken: HashSet<String> = HashSet::new();
    for (_, _, _, insts) in streams {
        for inst in insts {
            if let Pass1Inst::FnAddr16(_, label) = inst {
                address_taken.insert(label.clone());
            }
        }
    }

    let mut canonical_by_sig: HashMap<String, String> = HashMap::new();
    let mut dropped: HashSet<String> = HashSet::new();
    let mut rename: HashMap<String, String> = HashMap::new();
    for (name, is_isr, sram_used, insts) in streams {
        let eligible = !*is_isr
            && *sram_used == 0
            && name != "@main"
            && !name.starts_with("@__")
            && !name.starts_with("__isr_")
            && !address_taken.contains(name);
        if !eligible {
            continue;
        }
        let sig = function_signature(insts);
        match canonical_by_sig.get(&sig) {
            Some(canon) => {
                dropped.insert(name.clone());
                rename.insert(name.clone(), canon.clone());
            }
            None => {
                canonical_by_sig.insert(sig, name.clone());
            }
        }
    }
    (dropped, rename)
}

/// A canonical string signature of a function's emitted stream. It is invariant to the
/// function's own (unique) label names — references to labels DEFINED in the function are
/// renumbered to positional ids — but sensitive to every opcode and to references to symbols
/// defined elsewhere (those keep their name). Two functions with equal signatures therefore
/// emit identical machine code once placed.
fn function_signature(insts: &[Pass1Inst]) -> String {
    let mut internal: HashSet<&str> = HashSet::new();
    for inst in insts {
        if let Pass1Inst::Label(s) = inst {
            internal.insert(s.as_str());
        }
    }
    let mut ids: HashMap<String, usize> = HashMap::new();
    let mut norm = |s: &str| -> String {
        if internal.contains(s) {
            let next = ids.len();
            let id = *ids.entry(s.to_string()).or_insert(next);
            format!("I{}", id)
        } else {
            format!("X{}", s)
        }
    };
    let mut out = String::new();
    for inst in insts {
        match inst {
            Pass1Inst::Op(w) => out.push_str(&format!("O{:04x};", w)),
            Pass1Inst::DataWord(w) => out.push_str(&format!("D{:04x};", w)),
            Pass1Inst::Label(s) => out.push_str(&format!("L{};", norm(s))),
            Pass1Inst::RJumpL(s) => out.push_str(&format!("J{};", norm(s))),
            Pass1Inst::RCallL(s) => out.push_str(&format!("C{};", norm(s))),
            Pass1Inst::JmpAbsL(s) => out.push_str(&format!("A{};", norm(s))),
            Pass1Inst::BrbsL(b, s) => out.push_str(&format!("S{}:{};", b, norm(s))),
            Pass1Inst::BrbcL(b, s) => out.push_str(&format!("B{}:{};", b, norm(s))),
            Pass1Inst::FnAddr16(r, s) => out.push_str(&format!("F{}:{};", r, norm(s))),
            Pass1Inst::FlashAddr16(r, s) => out.push_str(&format!("H{}:{};", r, norm(s))),
        }
    }
    out
}

/// Rewrites any label an instruction references through the ICF rename map (dropped function
/// label -> canonical label). A label not in the map is left unchanged. Label *definitions*
/// are not rewritten: dropped functions are simply not emitted, and surviving functions keep
/// their own labels (which are never rename keys).
fn rename_label_refs(inst: &Pass1Inst, rename: &HashMap<String, String>) -> Pass1Inst {
    let map = |s: &String| rename.get(s).cloned().unwrap_or_else(|| s.clone());
    match inst {
        Pass1Inst::RJumpL(s) => Pass1Inst::RJumpL(map(s)),
        Pass1Inst::RCallL(s) => Pass1Inst::RCallL(map(s)),
        Pass1Inst::JmpAbsL(s) => Pass1Inst::JmpAbsL(map(s)),
        Pass1Inst::BrbsL(b, s) => Pass1Inst::BrbsL(*b, map(s)),
        Pass1Inst::BrbcL(b, s) => Pass1Inst::BrbcL(*b, map(s)),
        Pass1Inst::FnAddr16(r, s) => Pass1Inst::FnAddr16(*r, map(s)),
        Pass1Inst::FlashAddr16(r, s) => Pass1Inst::FlashAddr16(*r, map(s)),
        other => other.clone(),
    }
}

#[cfg(test)]
mod layout_tests {
    use crate::codegen::CodeGenerator;
    use crate::codegen::model::Pass1Inst;
    use crate::{devices, lexer, parser};

    fn compile(src: &str) -> Vec<Pass1Inst> {
        let toks = lexer::Lexer::new(src).tokenize().unwrap();
        let mut p = parser::Parser::new(toks);
        let ast = p.parse().unwrap();
        let dev = devices::lookup_device(p.active_target.trim()).unwrap();
        let mut cg = CodeGenerator::new();
        cg.target_core = dev.core.clone();
        cg.set_sram_start(dev.sram_start);
        cg.set_device_name(dev.name);
        cg.compile(&ast).unwrap()
    }

    #[test]
    fn flash_data_precedes_all_code() {
        // Flash data is read with LPM through a 16-bit Z: it goes right after the
        // startup code, so code growing past 64 KB cannot push it out of reach.
        let insts = compile(
            "target atmega2560\n@main {\n    flash str $s = \"abc\"\n    flash imut $t: u8[4] = 7\n    ram mut $r: u8[1] = 0\n    *($s + 1) + $t[2] -> $r[0]\n    loop * {}\n}\n",
        );
        let pos = |pred: &dyn Fn(&str) -> bool| {
            insts.iter().position(|i| matches!(i, Pass1Inst::Label(l) if pred(l))).unwrap()
        };
        let data = pos(&|l: &str| l.starts_with("$fstr:"));
        let arr = pos(&|l: &str| l.starts_with("$fdata:"));
        let main = pos(&|l: &str| l == "@main");
        assert!(data < main && arr < main, "flash data must come before the code");
    }
}

#[cfg(test)]
mod icf_tests {
    use super::*;

    #[test]
    fn identical_bodies_share_signature_modulo_labels() {
        // Two functions with different entry + internal label names but identical structure.
        let a = vec![
            Pass1Inst::Label("@a".into()),
            Pass1Inst::Op(0x2411),
            Pass1Inst::RJumpL("__nb_0_1".into()),
            Pass1Inst::Label("__nb_0_1".into()),
            Pass1Inst::RCallL("@shared".into()),
            Pass1Inst::Op(0x9508),
        ];
        let b = vec![
            Pass1Inst::Label("@b".into()),
            Pass1Inst::Op(0x2411),
            Pass1Inst::RJumpL("__nb_7_1".into()),
            Pass1Inst::Label("__nb_7_1".into()),
            Pass1Inst::RCallL("@shared".into()),
            Pass1Inst::Op(0x9508),
        ];
        assert_eq!(function_signature(&a), function_signature(&b));
    }

    #[test]
    fn different_external_calls_differ() {
        let a = vec![Pass1Inst::Label("@a".into()), Pass1Inst::RCallL("@x".into())];
        let b = vec![Pass1Inst::Label("@b".into()), Pass1Inst::RCallL("@y".into())];
        assert_ne!(function_signature(&a), function_signature(&b));
    }

    #[test]
    fn folds_duplicate_but_not_address_taken_or_main() {
        let dup_a = vec![Pass1Inst::Label("@a".into()), Pass1Inst::Op(0x9508)];
        let dup_b = vec![Pass1Inst::Label("@b".into()), Pass1Inst::Op(0x9508)];
        // @main is identical too but must never fold.
        let main = vec![Pass1Inst::Label("@main".into()), Pass1Inst::Op(0x9508)];
        let streams = vec![
            ("@main".to_string(), false, 0u16, main),
            ("@a".to_string(), false, 0u16, dup_a),
            ("@b".to_string(), false, 0u16, dup_b),
        ];
        let (dropped, rename) = fold_identical_functions(&streams);
        assert!(dropped.contains("@b"));
        assert!(!dropped.contains("@a"));
        assert!(!dropped.contains("@main"));
        assert_eq!(rename.get("@b").map(String::as_str), Some("@a"));
    }

    #[test]
    fn address_taken_is_not_folded() {
        let dup_a = vec![Pass1Inst::Label("@a".into()), Pass1Inst::Op(0x9508)];
        let dup_b = vec![Pass1Inst::Label("@b".into()), Pass1Inst::Op(0x9508)];
        // A third function takes @b's address.
        let user = vec![Pass1Inst::Label("@u".into()), Pass1Inst::FnAddr16(30, "@b".into())];
        let streams = vec![
            ("@a".to_string(), false, 0u16, dup_a),
            ("@b".to_string(), false, 0u16, dup_b),
            ("@u".to_string(), false, 0u16, user),
        ];
        let (dropped, _) = fold_identical_functions(&streams);
        assert!(!dropped.contains("@b"), "address-taken function must not fold");
    }
}

#[cfg(test)]
mod burn_tests {
    use crate::codegen::{resolve_labels_for, CodeGenerator};
    use crate::{devices, lexer, parser};

    /// Cycles a program takes on the simulator from reset until it halts.
    fn cycles(src: &str) -> u64 {
        let toks = lexer::Lexer::new(src).tokenize().unwrap();
        let mut p = parser::Parser::new(toks);
        let ast = p.parse().unwrap();
        let dev = devices::lookup_device(p.active_target.trim()).unwrap();
        let mut cg = CodeGenerator::new();
        cg.target_core = dev.core.clone();
        cg.set_sram_start(dev.sram_start);
        cg.set_device_name(dev.name);
        let insts = cg.compile(&ast).unwrap();
        let words = resolve_labels_for(&insts, 0, dev.flash_size / 2).unwrap();
        let vd = ik8bvm::devices::AVR_DEVICE_TABLE.iter().find(|d| d.name == dev.name).unwrap();
        let mut vm = ik8bvm::core::AvrVm::new(
            dev.name.to_string(),
            vd.core,
            dev.flash_size,
            dev.sram_size,
            dev.eeprom_size,
            dev.sram_start as u32,
        );
        vm.sp = vd.ram_end as u16;
        for (i, w) in words.iter().enumerate() {
            vm.flash[2 * i] = (*w & 0xFF) as u8;
            vm.flash[2 * i + 1] = (*w >> 8) as u8;
        }
        let mut n = 0u64;
        while vm.running && n < 10_000_000 {
            vm.step();
            n += 1;
        }
        assert!(!vm.running, "program did not halt");
        vm.cycles
    }

    #[test]
    fn burn_with_a_variable_counts_4_cycle_iterations_after_folding() {
        // `$n` folds to the constant 1000 once `@spin` is inlined; the call must
        // still run 1000 iterations of the 4-cycle loop, not burn 1000 cycles.
        let base = cycles("target atmega328p\n@main {\n}\n");
        let spun = cycles(
            "target atmega328p\n@spin($k: u16) {\n    ram imut $n: u16 = $k * 2\n    @burn($n)\n}\n@main {\n    @spin(500)\n}\n",
        );
        let spent = spun - base;
        assert!((4000..4100).contains(&spent), "@burn($n) with $n = 1000 spent {} cycles", spent);
    }

    #[test]
    fn burn_with_a_literal_is_a_cycle_count() {
        let base = cycles("target atmega328p\n@main {\n}\n");
        let spun = cycles("target atmega328p\n@main {\n    @burn(1000)\n}\n");
        assert_eq!(spun - base, 1000);
    }
}
