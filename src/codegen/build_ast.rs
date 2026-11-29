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

//! Lowers the parser AST (`ASTNode::Func`/`Isr`) into the typed SSA IR.
//!
//! AST-to-SSA lowering.
//! Scalar `$` variables become SSA values via the Braun builder; array-typed and
//! address-taken variables are backed by stack slots and accessed through
//! `stack_addr`/`load`/`store`. Hardware registers (`%NAME`) become `hw_read`/
//! `hw_write`. Intrinsics and user calls become `call`/`call_indirect`; their exact
//! AVR semantics are resolved later in instruction selection.

use super::builder::Builder;
use super::function::*;
use super::model::is_intrinsic_function;
use super::types::{IrType, Space, Width};
use crate::parser::{ASTNode, Expr, Stmt};
use std::collections::{HashMap, HashSet};

/// Program-wide facts needed for type inference of calls and constants.
pub struct ProgramInfo {
    /// `@fn` -> declared return type string.
    pub fn_ret: HashMap<String, String>,
    /// `@fn` -> declared parameter type strings (for argument coercion at call sites).
    pub fn_params: HashMap<String, Vec<String>>,
    /// `%CONST` / named const -> declared type string.
    pub const_ty: HashMap<String, String>,
    /// `%CONST` (name as written, with `%`) -> declared address/value. Lets an
    /// intrinsic that needs a register *address* as a compile-time literal (e.g.
    /// `@spm`'s SPMCSR operand) accept a per-device hardware-register constant.
    pub const_addr: HashMap<String, i32>,
    /// True when `@main` is referenced anywhere besides its definition (called or
    /// address-taken), i.e. its body may run more than once per reset.
    pub main_referenced: bool,
    /// File-scope variables, in declaration order.
    pub globals: Vec<Global>,
    /// EEPROM variables laid out so far (shared by every function).
    pub eeprom: std::cell::RefCell<EepromLayout>,
}

/// The program's EEPROM variables. Each declaration gets a fixed address the
/// first time it is lowered; its initialiser is part of the EEPROM image (the
/// `.eep` file programmed with the chip), never stored at run time.
#[derive(Default, Debug)]
pub struct EepromLayout {
    /// (function, variable) -> data symbol (`$eep:<addr>:<hex bytes>`).
    syms: HashMap<(String, String), String>,
    /// Initial EEPROM contents from byte 0 (gaps never occur).
    pub image: Vec<u8>,
}

/// A file-scope variable. RAM globals live at a fixed SRAM address named by
/// `sym` (`$glob:<name>:<bytes>`); flash globals are read-only data in program
/// memory (`$fdata:...`). Every access is a real load or store, never cached in
/// a register, so a value written by an ISR is seen by the next read in `@main`.
#[derive(Clone, Debug)]
pub struct Global {
    pub name: String,
    pub ty: String,
    pub init: Expr,
    pub is_mut: bool,
    pub line: usize,
    pub sym: String,
}

impl ProgramInfo {
    pub fn from_ast(ast: &[ASTNode]) -> Self {
        let mut fn_ret = HashMap::new();
        let mut fn_params = HashMap::new();
        let mut const_ty = HashMap::new();
        let mut const_addr = HashMap::new();
        let mut globals = Vec::new();
        for node in ast {
            match node {
                ASTNode::Func {
                    name,
                    ret_ty,
                    params,
                    ..
                } => {
                    fn_ret.insert(name.clone(), ret_ty.clone());
                    fn_params.insert(
                        name.clone(),
                        params.iter().map(|(_, t)| t.clone()).collect(),
                    );
                }
                ASTNode::Const { name, ty, value } => {
                    const_ty.insert(name.clone(), ty.clone());
                    const_addr.insert(name.clone(), *value);
                }
                ASTNode::Isr { .. } => {}
                ASTNode::Global { decl: Stmt::VarDecl { name, ty, expr, is_mut }, line } => {
                    let sym = if ty.starts_with("flash ") {
                        String::new() // filled in by `check_globals` (needs the value)
                    } else {
                        global_symbol(name, ty)
                    };
                    globals.push(Global {
                        name: name.clone(),
                        ty: ty.clone(),
                        init: expr.clone(),
                        is_mut: *is_mut,
                        line: *line,
                        sym,
                    });
                }
                ASTNode::Global { .. } => {}
            }
        }
        let main_referenced = format!("{:?}", ast).matches("\"@main\"").count() > 1;
        ProgramInfo {
            fn_ret,
            fn_params,
            const_ty,
            const_addr,
            main_referenced,
            globals,
            eeprom: Default::default(),
        }
    }

    fn global(&self, name: &str) -> Option<&Global> {
        self.globals.iter().find(|g| g.name == name)
    }

    /// Validates the file-scope variables and lays out flash ones.
    fn check_globals(&mut self) -> Result<(), String> {
        let mut seen: HashMap<String, usize> = HashMap::new();
        let consts = self.const_addr.clone();
        for g in &mut self.globals {
            let at = format!("line {}", g.line);
            if let Some(prev) = seen.insert(g.name.clone(), g.line) {
                return Err(format!(
                    "Semantic Error: file-scope variable '{}' is declared twice (line {} and {})",
                    g.name, prev, g.line
                ));
            }
            if g.ty.starts_with("eeprom ") {
                return Err(format!(
                    "Semantic Error: file-scope EEPROM variable '{}' ({}) is not supported; \
                     EEPROM is persistent, so declare it inside a function, where its \
                     initializer runs when the declaration is reached",
                    g.name, at
                ));
            }
            if g.ty.starts_with("str ") {
                return Err(format!(
                    "Semantic Error: file-scope string '{}' ({}) is not supported; use a \
                     `u8[N]` array or declare the string inside a function",
                    g.name, at
                ));
            }
            // The initializer is a compile-time constant, or the address of a
            // function (a dispatch table entry).
            let ety = IrType::from_decl(&g.ty);
            let value = const_init(&g.init, ety, &consts);
            let fn_addr = matches!(&g.init, Expr::AddrOf(inner) if matches!(&**inner, Expr::VarRef(n) if n.starts_with('@')));
            if value.is_none() && !fn_addr {
                return Err(format!(
                    "Semantic Error: the initializer of file-scope variable '{}' ({}) must be a \
                     compile-time constant or `&@function`",
                    g.name, at
                ));
            }
            if let Some(v) = value {
                if !g.ty.starts_with("ptr ") && !g.ty.starts_with("fn") && !literal_fits(v, ety) {
                    return Err(format!(
                        "Type Error: initializer {} of file-scope variable '{}' does not fit in type '{}'",
                        v, g.name, ety
                    ));
                }
            }
            if g.ty.starts_with("flash ") {
                let v = value.ok_or_else(|| {
                    format!("Semantic Error: the initializer of flash variable '{}' ({}) must be a compile-time constant", g.name, at)
                })?;
                let count = if g.ty.contains('[') { array_count(&g.ty) } else { 1 };
                let mut hex = String::new();
                for _ in 0..count {
                    for k in 0..ety.bytes() {
                        hex.push_str(&format!("{:02X}", (v >> (8 * k)) & 0xFF));
                    }
                }
                g.sym = format!("$fdata:file:{}:{}", g.name, hex);
            }
        }
        Ok(())
    }

    fn has_function(&self, name: &str) -> bool {
        self.fn_ret.contains_key(name)
    }

    fn is_direct_callee(&self, name: &str) -> bool {
        self.has_function(name) || is_intrinsic_function(name)
    }
}

/// Lowers every reachable function/ISR in a program to SSA IR. Unreachable
/// functions are skipped: they are never emitted anyway, and compiling dead code
/// can hit lowering corner cases that a live program never reaches (e.g. a
/// peripheral helper whose per-device address constants are all zero on a part
/// that lacks that peripheral, which constant-folds a guard into a degenerate
/// branch). ISRs are roots and always lowered.
/// Every top-level function name in the program (used to lower all functions, e.g.
/// for IR inspection or unit tests, rather than only those reachable from `@main`).
pub fn all_function_names(ast: &[ASTNode]) -> HashSet<String> {
    ast.iter()
        .filter_map(|n| match n {
            ASTNode::Func { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect()
}

pub fn lower_program(
    ast: &[ASTNode],
    reachable: &HashSet<String>,
    warnings: &mut Vec<String>,
) -> Result<Vec<IrFunction>, String> {
    lower_program_full(ast, reachable, warnings).map(|(f, _)| f)
}

/// Like [`lower_program`], and also returns the initial EEPROM image.
pub fn lower_program_full(
    ast: &[ASTNode],
    reachable: &HashSet<String>,
    warnings: &mut Vec<String>,
) -> Result<(Vec<IrFunction>, Vec<u8>), String> {
    let mut info = ProgramInfo::from_ast(ast);
    info.check_globals()?;
    for node in ast {
        if let ASTNode::Const { name, ty, value } = node {
            if name.starts_with('%') {
                // For a `%REG` constant the declared type is the register's width and
                // the value is its address, which only has to fit the data address space.
                if *value < 0 || *value > 0xFFFF {
                    return Err(format!(
                        "Type Error: hardware register '{}' address {} is outside the 16-bit address space",
                        name, value
                    ));
                }
            } else if !literal_fits(i64::from(*value), IrType::from_decl(ty)) {
                return Err(format!(
                    "Type Error: constant '{}' value {} does not fit in type '{}'",
                    name, value, ty
                ));
            }
        }
    }
    let mut out = Vec::new();
    for node in ast {
        match node {
            ASTNode::Func {
                name,
                params,
                ret_ty,
                body,
            } => {
                if reachable.contains(name) {
                    out.push(lower_function(name, params, ret_ty, body, &info, warnings)?);
                }
            }
            ASTNode::Isr { vector, body } => {
                let isr_name = format!("__isr_{}", vector);
                out.push(lower_function(&isr_name, &[], "void", body, &info, warnings)?);
            }
            ASTNode::Const { .. } | ASTNode::Global { .. } => {}
        }
    }
    let image = std::mem::take(&mut info.eeprom.borrow_mut().image);
    Ok((out, image))
}

fn lower_function(
    name: &str,
    params: &[(String, String)],
    ret_ty: &str,
    body: &[Stmt],
    info: &ProgramInfo,
    warnings: &mut Vec<String>,
) -> Result<IrFunction, String> {
    let body = &resolve_scopes(params, body, &info.globals)?;
    let mut lo = Lower::new(name, IrType::from_decl(ret_ty), info);

    // File-scope variables are visible everywhere and always memory-backed.
    for g in &info.globals {
        lo.var_decl.insert(g.name.clone(), g.ty.clone());
        lo.slot_backed.insert(g.name.clone());
        if !g.is_mut {
            lo.immutable.insert(g.name.clone());
        }
        if g.ty.starts_with("flash ") {
            lo.flash_syms.insert(g.name.clone(), g.sym.clone());
        } else {
            lo.global_syms.insert(g.name.clone(), g.sym.clone());
        }
    }

    // Collect declared variable types and the slot-backed set before walking the body.
    for (pn, pt) in params {
        lo.var_decl.insert(pn.clone(), pt.clone());
    }
    collect_decls(body, &mut lo.var_decl);
    collect_immutable(body, &mut lo.immutable);
    collect_slot_backed(body, &lo.var_decl, &mut lo.slot_backed);
    // An EEPROM variable always lives in the EEPROM: every access is a real
    // EEPROM read or write.
    for (n, t) in &lo.var_decl {
        if t.starts_with("eeprom ") {
            lo.slot_backed.insert(n.clone());
        }
    }

    // Entry-block ABI parameters bind to SSA variables (scalars) or stack slots.
    for (pn, pt) in params {
        let ty = IrType::from_decl(pt);
        if lo.slot_backed.contains(pn) {
            // Address-taken parameter: materialize a slot and store the incoming value.
            let slot = lo.ensure_slot(pn);
            let var = lo.b.intern_var(pn, ty);
            let v = lo.b.append_param(var, ty);
            let addr = lo.b.stack_addr(slot, IrType::Ptr { space: Space::Ram });
            lo.b.store(Space::Ram, addr, v);
        } else {
            let var = lo.b.intern_var(pn, ty);
            lo.b.append_param(var, ty);
        }
    }
    lo.b.seal_block(lo.b.entry());

    if name == "@main" {
        lo.init_globals().map_err(|e| source_names(&e))?;
    }
    lo.lower_block(body).map_err(|e| source_names(&e))?;

    if ret_ty != "void" && !ret_ty.is_empty() && !always_returns(body) {
        lo.warnings.push(format!(
            "function '{}' can reach its end without a `return`; it then returns 0",
            name
        ));
    }

    // A fall-through end with no explicit return: emit a void/zero return.
    if !lo.b.is_filled(lo.b.current_block()) {
        let rv = lo.ret_ty_default();
        lo.b.ret(rv);
    }

    warnings.extend(lo.warnings.drain(..).map(|w| source_names(&w)));
    Ok(lo.b.finalize())
}

/// Lexical scoping. Every block (function body, branch, case, loop body) is a
/// scope; a range loop's induction variable belongs to its body. A name may be
/// declared once per function along any path of nested scopes: redeclaring a
/// name that is visible (a parameter, an enclosing block's variable or the
/// loop's own induction variable) is an error, because the lowering would
/// otherwise silently alias the two. Sibling scopes may reuse a name, even
/// with another type; those declarations are distinct variables, so they are
/// renamed apart here (`$x`, `$x#2`, ...) before lowering, which keys
/// variables by name. Diagnostics map the names back with `source_names`.
fn resolve_scopes(params: &[(String, String)], body: &[Stmt], globals: &[Global]) -> Result<Vec<Stmt>, String> {
    struct Scopes {
        stack: Vec<HashMap<String, (String, usize)>>,
        count: HashMap<String, usize>,
        line: usize,
        /// Names declared at file scope (the outermost scope).
        file: HashSet<String>,
    }
    impl Scopes {
        fn lookup(&self, n: &str) -> Option<&(String, usize)> {
            self.stack.iter().rev().find_map(|s| s.get(n))
        }
        fn declare(&mut self, n: &str) -> Result<String, String> {
            if let Some((_, l)) = self.lookup(n) {
                let at = if self.file.contains(n) {
                    format!("at file scope, line {}", l)
                } else if *l == 0 {
                    "as a parameter".to_string()
                } else {
                    format!("at line {}", l)
                };
                return Err(format!(
                    "Semantic Error: '{}' is already declared in this scope ({}); \
                     an inner block cannot redeclare a visible name (line {})",
                    n, at, self.line
                ));
            }
            let k = self.count.entry(n.to_string()).or_insert(0);
            *k += 1;
            let unique = if *k == 1 { n.to_string() } else { format!("{}#{}", n, k) };
            let line = self.line;
            self.stack.last_mut().unwrap().insert(n.to_string(), (unique.clone(), line));
            Ok(unique)
        }
        fn rename(&self, n: &str) -> String {
            self.lookup(n).map_or_else(|| n.to_string(), |(u, _)| u.clone())
        }
        fn expr(&self, e: &Expr) -> Expr {
            match e {
                Expr::VarRef(n) => Expr::VarRef(self.rename(n)),
                Expr::AddrOf(x) => Expr::AddrOf(Box::new(self.expr(x))),
                Expr::Deref(x) => Expr::Deref(Box::new(self.expr(x))),
                Expr::BinOp { left, op, right } => Expr::BinOp {
                    left: Box::new(self.expr(left)),
                    op: op.clone(),
                    right: Box::new(self.expr(right)),
                },
                Expr::UnaryOp { op, expr } => Expr::UnaryOp { op: op.clone(), expr: Box::new(self.expr(expr)) },
                Expr::Call { name, args } => {
                    // `@$f(...)` / `@$t[](...)` name the callee variable.
                    let name = match name.strip_prefix("@$") {
                        Some(rest) => {
                            let (v, idx) = match rest.strip_suffix("[]") {
                                Some(v) => (v, "[]"),
                                None => (rest, ""),
                            };
                            let r = self.rename(&format!("${}", v));
                            format!("@{}{}", r, idx)
                        }
                        None => name.clone(),
                    };
                    Expr::Call { name, args: args.iter().map(|a| self.expr(a)).collect() }
                }
                other => other.clone(),
            }
        }
        fn block(&mut self, stmts: &[Stmt], bind: Option<(&str, &mut String)>) -> Result<Vec<Stmt>, String> {
            self.stack.push(HashMap::new());
            if let Some((n, out)) = bind {
                *out = self.declare(n)?;
            }
            let mut res = Vec::with_capacity(stmts.len());
            for st in stmts {
                res.push(self.stmt(st)?);
            }
            self.stack.pop();
            Ok(res)
        }
        fn stmt(&mut self, st: &Stmt) -> Result<Stmt, String> {
            Ok(match st {
                Stmt::Line(l) => {
                    self.line = *l;
                    Stmt::Line(*l)
                }
                Stmt::VarDecl { name, ty, expr, is_mut } => {
                    // The initializer is evaluated before the name exists.
                    let expr = self.expr(expr);
                    let name = self.declare(name)?;
                    Stmt::VarDecl { name, ty: ty.clone(), expr, is_mut: *is_mut }
                }
                Stmt::Assign { expr, target, op } => {
                    Stmt::Assign { expr: self.expr(expr), target: self.expr(target), op: op.clone() }
                }
                Stmt::LoopInfinite { body } => Stmt::LoopInfinite { body: self.block(body, None)? },
                Stmt::LoopRange { start, end, var_name, body } => {
                    let (start, end) = (self.expr(start), self.expr(end));
                    let mut v = String::new();
                    let body = self.block(body, Some((var_name, &mut v)))?;
                    Stmt::LoopRange { start, end, var_name: v, body }
                }
                Stmt::Conditional { cond, then_block, else_block } => Stmt::Conditional {
                    cond: self.expr(cond),
                    then_block: self.block(then_block, None)?,
                    else_block: match else_block {
                        Some(b) => Some(self.block(b, None)?),
                        None => None,
                    },
                },
                Stmt::Switch { expr, cases, default } => {
                    let expr = self.expr(expr);
                    let mut cs = Vec::with_capacity(cases.len());
                    for (k, b) in cases {
                        cs.push((self.expr(k), self.block(b, None)?));
                    }
                    let default = match default {
                        Some(b) => Some(self.block(b, None)?),
                        None => None,
                    };
                    Stmt::Switch { expr, cases: cs, default }
                }
                Stmt::Return { val } => Stmt::Return { val: val.as_ref().map(|v| self.expr(v)) },
                Stmt::ExprStmt { expr } => Stmt::ExprStmt { expr: self.expr(expr) },
            })
        }
    }
    let mut sc = Scopes { stack: vec![HashMap::new()], count: HashMap::new(), line: 0, file: HashSet::new() };
    for g in globals {
        sc.line = g.line;
        sc.declare(&g.name)?;
        sc.file.insert(g.name.clone());
    }
    sc.stack.push(HashMap::new());
    sc.line = 0;
    for (pn, _) in params {
        sc.declare(pn)?;
    }
    sc.block(body, None)
}

/// Maps the internal names of `resolve_scopes` (`$x#2`) back to source names.
fn source_names(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut it = msg.chars().peekable();
    while let Some(c) = it.next() {
        if c == '#' && it.peek().map_or(false, |d| d.is_ascii_digit()) {
            while it.peek().map_or(false, |d| d.is_ascii_digit()) {
                it.next();
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Whether every path through `stmts` ends in `return` or an endless loop.
fn always_returns(stmts: &[Stmt]) -> bool {
    stmts.iter().rev().find(|s| !matches!(s, Stmt::Line(_))).map_or(false, |s| match s {
        Stmt::Return { .. } | Stmt::LoopInfinite { .. } => true,
        Stmt::Conditional { then_block, else_block: Some(e), .. } => always_returns(then_block) && always_returns(e),
        Stmt::Switch { cases, default: Some(d), .. } => {
            always_returns(d) && cases.iter().all(|(_, b)| always_returns(b))
        }
        _ => false,
    }) || stmts.iter().any(|s| matches!(s, Stmt::Return { .. } | Stmt::LoopInfinite { .. }))
}

struct Lower<'a> {
    /// Source line of the statement being lowered (0 = unknown).
    line: usize,
    b: Builder,
    info: &'a ProgramInfo,
    ret_ty: IrType,
    fn_name: String,
    var_decl: HashMap<String, String>,
    slot_backed: HashSet<String>,
    slots: HashMap<String, StackSlot>,
    /// Names declared `imut` (immutable). Assigning to one is a compile error.
    immutable: HashSet<String>,
    /// Targets already warned about implicit narrowing (one warning per target).
    narrow_warned: HashSet<String>,
    /// Non-fatal diagnostics produced while lowering this function; collected
    /// into `CodeGenerator::warnings` so front ends decide how to present them.
    warnings: Vec<String>,
    temp_id: u32,
    /// Nesting depth of loop statements at the point being lowered.
    loop_depth: u32,
    /// Flash-resident arrays: variable name -> data symbol (`$fdata:...`)
    /// whose bytes are emitted into the program image.
    flash_syms: HashMap<String, String>,
    /// RAM file-scope variables: name -> data symbol (`$glob:...`).
    global_syms: HashMap<String, String>,
    /// EEPROM variables: name -> data symbol (`$eep:...`).
    eeprom_syms: HashMap<String, String>,
}

impl<'a> Lower<'a> {
    fn new(name: &str, ret_ty: IrType, info: &'a ProgramInfo) -> Self {
        Lower {
            line: 0,
            b: Builder::new(name, ret_ty),
            info,
            ret_ty,
            fn_name: name.to_string(),
            var_decl: HashMap::new(),
            slot_backed: HashSet::new(),
            slots: HashMap::new(),
            immutable: HashSet::new(),
            narrow_warned: HashSet::new(),
            warnings: Vec::new(),
            temp_id: 0,
            loop_depth: 0,
            flash_syms: HashMap::new(),
            global_syms: HashMap::new(),
            eeprom_syms: HashMap::new(),
        }
    }

    /// Base address of a memory-backed variable: a flash array is a data
    /// symbol in program memory, everything else a stack slot.
    fn base_addr(&mut self, name: &str) -> Value {
        if let Some(sym) = self.flash_syms.get(name).cloned() {
            return self.b.symbol_addr(sym, IrType::Ptr { space: Space::Flash });
        }
        if let Some(sym) = self.global_syms.get(name).cloned() {
            return self.b.symbol_addr(sym, IrType::Ptr { space: Space::Ram });
        }
        if let Some(sym) = self.eeprom_syms.get(name).cloned() {
            return self.b.symbol_addr(sym, IrType::Ptr { space: Space::Eeprom });
        }
        let slot = self.ensure_slot(name);
        let space = self.var_space(name);
        self.b.stack_addr(slot, IrType::Ptr { space })
    }

    /// Value of a compile-time constant initializer (`5`, `-5`, `'A'`, a value
    /// constant), as required for data placed in program memory.
    fn const_value(&self, e: &Expr, ty: IrType) -> Option<i64> {
        const_init(e, ty, &self.info.const_addr)
    }

    fn ret_ty_default(&mut self) -> Option<Value> {
        match self.ret_ty {
            IrType::Void => None,
            ty => Some(self.b.iconst(0, ty)),
        }
    }

    fn ensure_slot(&mut self, name: &str) -> StackSlot {
        if let Some(&s) = self.slots.get(name) {
            return s;
        }
        let decl = self.var_decl.get(name).cloned().unwrap_or_else(|| "u8".to_string());
        let size = decl_byte_size(&decl);
        let slot = self.b.f.new_stack_slot(size, self.var_space(name), name);
        self.slots.insert(name.to_string(), slot);
        slot
    }

    // ---- type inference ----

    fn var_ty(&self, name: &str) -> IrType {
        self.var_decl
            .get(name)
            .map(|t| IrType::from_decl(t))
            .unwrap_or(IrType::U8)
    }

    /// Best-effort type of an expression. `expected` biases literal width/sign/frac.
    fn expr_ty(&self, e: &Expr, expected: Option<IrType>) -> IrType {
        match e {
            Expr::Literal(v) => {
                match expected {
                    Some(t @ IrType::Int { .. }) | Some(t @ IrType::Ptr { .. }) => t,
                    _ if *v > 255 || *v < 0 => IrType::U16,
                    _ => IrType::U8,
                }
            }
            Expr::FloatLiteral(_) => expected.unwrap_or(IrType::Int {
                width: Width::W16,
                signed: true,
                frac: 8,
            }),
            Expr::StringLit(_) | Expr::AddrOf(_) => IrType::Ptr { space: Space::Ram },
            Expr::Deref(inner) => self.pointee_ty(inner),
            Expr::VarRef(name) => {
                if let Some(rest) = name.strip_prefix('%') {
                    self.info
                        .const_ty
                        .get(name)
                        .or_else(|| self.info.const_ty.get(rest))
                        .map(|t| IrType::from_decl(t))
                        .unwrap_or(IrType::U8)
                } else if let Some(t) = self.info.const_ty.get(name) {
                    // Plain value constant.
                    IrType::from_decl(t)
                } else {
                    self.var_ty(name)
                }
            }
            Expr::BinOp { left, op, right } => {
                if op == "[]" {
                    return self.elem_ty(left);
                }
                if is_cmp_or_logical(op) {
                    return IrType::Bool;
                }
                // Infer operands from THEIR OWN types, not the outer expected type. Passing
                // `expected` down would re-type an integer literal as fixed-point in a
                // fixed-point context (e.g. `$u16 * 256` inside an r16 expression would
                // wrongly become a Q8.8 multiply). A binop's type is governed by its
                // operands; context only coerces the final result.
                let lt = self.expr_ty(left, None);
                let rt = self.expr_ty(right, None);
                let base = join_ty(lt, rt);
                match (base, expected) {
                    (
                        IrType::Int { frac: 0, .. },
                        Some(exp @ IrType::Int { frac: 0, .. }),
                    ) => join_ty(base, exp),
                    (
                        IrType::Int { frac, .. },
                        Some(exp @ IrType::Int { .. }),
                    ) if frac > 0 => join_ty(base, exp),
                    _ => base,
                }
            }
            Expr::UnaryOp { op, expr } => {
                if op == "!" {
                    IrType::Bool
                } else {
                    // Arithmetic on a `bool` is byte arithmetic (as with the binary
                    // operators): `~$b` and `-$b` are `u8` values, so a `bool` never
                    // holds anything but 0 or 1.
                    match self.expr_ty(expr, expected) {
                        IrType::Bool => IrType::U8,
                        t => t,
                    }
                }
            }
            Expr::Call { name, .. } => {
                // Indirect call `@$var(...)`: the return type comes from the
                // variable's declared `fn(...) -> R` type, not from `fn_ret`.
                if let Some(var) = name.strip_prefix("@$") {
                    let var = var.strip_suffix("[]").unwrap_or(var);
                    return match self.var_decl.get(&format!("${}", var)).and_then(|d| fn_sig(d)) {
                        Some((_, Some(r))) => IrType::from_decl(&r),
                        Some((_, None)) => IrType::Void,
                        None => IrType::U8,
                    };
                }
                self.info
                    .fn_ret
                    .get(name)
                    .map(|t| IrType::from_decl(t))
                    .unwrap_or(IrType::U8)
            }
        }
    }

    /// Element type of an array variable reference (the `left` of a `[]`).
    fn elem_ty(&self, base: &Expr) -> IrType {
        if let Expr::VarRef(name) = base {
            if let Some(decl) = self.var_decl.get(name) {
                if decl.starts_with("str ") {
                    return IrType::U8;
                }
                // `$p[i]` on a pointer is `*($p + i)`: the element is the pointee.
                if decl.starts_with("ptr ") {
                    return self.pointee_ty(base);
                }
                return IrType::from_decl(decl);
            }
        }
        IrType::U8
    }

    /// Whether `e` is pointer-valued (a pointer variable, an address-of, or
    /// pointer +/- integer), for element-scaled pointer arithmetic.
    fn is_ptr_expr(&self, e: &Expr) -> bool {
        match e {
            Expr::VarRef(name) => self.var_decl.get(name).map_or(false, |d| d.starts_with("ptr ")),
            Expr::BinOp { left, op, .. } if op == "+" || op == "-" => self.is_ptr_expr(left),
            _ => false,
        }
    }

    /// Pointee type of a pointer-valued expression (for `*p`).
    fn pointee_ty(&self, ptr: &Expr) -> IrType {
        match ptr {
            Expr::VarRef(name) => {
                if let Some(decl) = self.var_decl.get(name) {
                    if let Some(rest) = decl.strip_prefix("ptr ") {
                        let mut it = rest.splitn(2, ' ');
                        let _space = it.next();
                        if let Some(pointee) = it.next() {
                            return IrType::from_decl(pointee);
                        }
                    }
                }
            }
            Expr::BinOp { left, op, .. } if op == "+" || op == "-" => {
                return self.pointee_ty(left);
            }
            _ => {}
        }
        IrType::U8
    }

    fn pointer_space(&self, ptr: &Expr) -> Space {
        match ptr {
            Expr::VarRef(name) => {
                if let Some(decl) = self.var_decl.get(name) {
                    if let Some(rest) = decl.strip_prefix("ptr ") {
                        if let Some(sp) = rest.split(' ').next() {
                            return super::types::space_from_str(sp);
                        }
                    }
                    if let Some(rest) = decl.strip_prefix("str ") {
                        return super::types::space_from_str(rest.trim());
                    }
                }
            }
            Expr::StringLit(_) => return Space::Ram,
            Expr::BinOp { left, op, .. } if op == "+" || op == "-" => {
                return self.pointer_space(left);
            }
            Expr::AddrOf(inner) => {
                if matches!(&**inner, Expr::VarRef(name) if name.starts_with('@')) {
                    return Space::Flash;
                }
                return Space::Ram;
            }
            _ => {}
        }
        Space::Ram
    }

    // ---- statements ----

    fn lower_block(&mut self, stmts: &[Stmt]) -> Result<(), String> {
        for s in stmts {
            if self.b.is_filled(self.b.current_block()) {
                // Unreachable tail after a terminator; start a fresh block to keep
                // construction well-formed.
                let cont = self.b.create_block();
                self.b.seal_block(cont);
                self.b.switch_to_block(cont);
            }
            if let Err(e) = self.lower_stmt(s) {
                return Err(self.at_line(e));
            }
        }
        Ok(())
    }

    /// Appends the current source line to an error that does not carry one yet.
    fn at_line(&self, e: String) -> String {
        if self.line == 0 || e.contains(" line ") || e.contains("(line ") || e.contains("\n") {
            e
        } else {
            format!("{} (line {})", e, self.line)
        }
    }

    fn lower_stmt(&mut self, s: &Stmt) -> Result<(), String> {
        match s {
            Stmt::Line(l) => {
                self.line = *l;
                Ok(())
            }
            Stmt::VarDecl { name, ty, expr, .. } => {
                self.var_decl.insert(name.clone(), ty.clone());
                let it = IrType::from_decl(ty);
                // A `flash str` keeps its bytes in program memory (read on demand via LPM),
                // never copied into SRAM. The handle is the flash byte address of the data.
                if ty == "str flash" {
                    if let Expr::StringLit(s) = expr {
                        let v = self.b.symbol_addr(
                            format!("$fstr:{}", s),
                            IrType::Ptr { space: Space::Flash },
                        );
                        let var = self.b.intern_var(name, IrType::Ptr { space: Space::Flash });
                        self.b.def_var(var, v);
                        return Ok(());
                    }
                }
                if ty.starts_with("eeprom ") {
                    return self.declare_eeprom(name, ty, expr);
                }
                if ty.starts_with("flash ") && ty.contains('[') {
                    // A flash array is read-only data in program memory: its
                    // contents (the initializer in every element) are emitted
                    // into the image at build time; nothing runs at run time.
                    let ety = IrType::from_decl(ty);
                    let count = array_count(ty);
                    let v = self.const_value(expr, ety).ok_or_else(|| {
                        format!(
                            "Semantic Error: the initializer of flash array '{}' must be a compile-time constant",
                            name
                        )
                    })?;
                    if !literal_fits(v, ety) {
                        return Err(format!(
                            "Type Error: initializer {} of flash array '{}' does not fit in type '{}'",
                            v, name, ety
                        ));
                    }
                    let mut hex = String::new();
                    for _ in 0..count {
                        for k in 0..ety.bytes() {
                            hex.push_str(&format!("{:02X}", (v >> (8 * k)) & 0xFF));
                        }
                    }
                    let sym = format!("$fdata:{}:{}:{}", self.fn_name, name, hex);
                    self.flash_syms.insert(name.clone(), sym);
                    return Ok(());
                }
                if self.slot_backed.contains(name) {
                    let slot = self.ensure_slot(name);
                    if !ty.contains('[') {
                        // Scalar slot init: store the initial value at the base.
                        // Coerce to the declared type so a wider initializer narrows
                        // (e.g. `ram $b: u8 = <u16>` truncates), matching assignment.
                        let v = self.lower_expr(expr, Some(it))?;
                        let v = self.coerce_to(v, it);
                        let space = self.var_space(name);
                        let addr = self.b.stack_addr(slot, IrType::Ptr { space });
                        self.b.store(space, addr, v);
                    } else if !ty.starts_with("flash ") && !ty.starts_with("eeprom ") {
                        // RAM array init: fill every element with the initializer value
                        // (RAM is not zeroed at reset). A LOOP is used rather than unrolled
                        // stores so a large array (e.g. `u8[128]`) does not explode into
                        // hundreds of instructions / register pressure.
                        // Exception: the startup code clears every static slot, so a
                        // zero fill that runs once (top level of `@main`) is redundant.
                        let once = self.fn_name == "@main" && self.loop_depth == 0 && !self.info.main_referenced;
                        if !(once && matches!(expr, Expr::Literal(0))) {
                            self.lower_array_init(name, slot, ty, expr)?;
                        }
                    }
                } else {
                    // Coerce to the declared type so a wider initializer narrows
                    // (e.g. `ram $x: u8 = <u16>` truncates), matching assignment.
                    let v = self.lower_expr(expr, Some(it))?;
                    let v = self.coerce_to(v, it);
                    let v = self.retype(v, it);
                    let var = self.b.intern_var(name, it);
                    self.b.def_var(var, v);
                }
                Ok(())
            }
            Stmt::Assign { expr, target, op } => self.lower_assign(target, expr, op),
            Stmt::Conditional {
                cond,
                then_block,
                else_block,
            } => self.lower_conditional(cond, then_block, else_block.as_deref()),
            Stmt::LoopRange {
                start,
                end,
                var_name,
                body,
            } => self.lower_loop_range(start, end, var_name, body),
            Stmt::LoopInfinite { body } => self.lower_loop_infinite(body),
            Stmt::Switch {
                expr,
                cases,
                default,
            } => self.lower_switch(expr, cases, default.as_deref()),
            Stmt::Return { val } => {
                let rv = match val {
                    Some(e) => {
                        // Convert to the declared return type (a narrower value is
                        // sign- or zero-extended according to its own type).
                        let v = self.lower_expr(e, Some(self.ret_ty))?;
                        if matches!(self.ret_ty, IrType::Void) { Some(v) } else { Some(self.coerce_to(v, self.ret_ty)) }
                    }
                    None => self.ret_ty_default(),
                };
                self.b.ret(rv);
                Ok(())
            }
            Stmt::ExprStmt { expr } => {
                self.lower_expr_effect(expr)?;
                Ok(())
            }
        }
    }

    fn lower_assign(&mut self, target: &Expr, expr: &Expr, op: &str) -> Result<(), String> {
        // Reject writes to immutable (`imut`) variables, including writes to their
        // array elements (`imut $a[i] -> ...`). Hardware registers (`%REG`) are exempt.
        if let Some(base) = assign_base_var(target) {
            if !base.starts_with('%') && self.immutable.contains(base) {
                return Err(format!(
                    "Immutability Error: cannot assign to immutable variable '{}'. Declare it with `mut` to allow assignment.",
                    base
                ));
            }
            if base.starts_with('$') && !self.var_decl.contains_key(base) {
                return Err(format!(
                    "Semantic Error: undefined variable '{}' in function '{}' (declare it first, e.g. `ram mut {}: u8 = 0`)",
                    base, self.fn_name, base
                ));
            }
            if !base.starts_with('$') && !base.starts_with('%') {
                return Err(format!(
                    "Semantic Error: cannot assign to '{}'; only variables ($), hardware registers (%), array elements and dereferenced pointers are assignable",
                    base
                ));
            }
        }

        let tty = self.expr_ty(target, None);
        self.warn_if_narrowing(target, expr, tty);
        // Compound assignment: target = target <op> expr.
        let rhs = if op == "->" {
            let r = self.lower_expr(expr, Some(tty))?;
            let r = self.coerce_to(r, tty);
            self.retype(r, tty)
        } else {
            let cur = self.lower_expr(target, Some(tty))?;
            let cur = self.coerce_to(cur, tty);
            let e = self.lower_expr(expr, Some(tty))?;
            let e = self.coerce_to(e, tty);
            let compound = op.strip_prefix("->").unwrap_or(op);
            let bop = bin_op(compound).ok_or_else(|| format!("unsupported compound op '{}'", op))?;
            if tty == IrType::Bool {
                // `bool` arithmetic is byte arithmetic followed by a truth test.
                let r = self.b.binary(bop, cur, e, IrType::U8);
                self.coerce_to(r, IrType::Bool)
            } else {
                self.b.binary(bop, cur, e, tty)
            }
        };

        match target {
            Expr::VarRef(name) if name.starts_with('%') => {
                self.b.hw_write(hw_reg_name(name), rhs);
                Ok(())
            }
            Expr::VarRef(name) if self.slot_backed.contains(name) => {
                let space = self.var_space(name);
                let addr = self.base_addr(name);
                self.b.store(space, addr, rhs);
                Ok(())
            }
            Expr::VarRef(name) => {
                let var = self.b.intern_var(name, tty);
                self.b.def_var(var, rhs);
                Ok(())
            }
            Expr::BinOp { left, op: idx, right } if idx == "[]" => {
                let addr = self.array_elem_addr(left, right)?;
                let space = self.array_space(left);
                self.b.store(space, addr, rhs);
                Ok(())
            }
            Expr::Deref(inner) => {
                let space = self.pointer_space(inner);
                let addr = self.lower_expr(inner, Some(IrType::Ptr { space }))?;
                let addr = self.as_address(addr);
                self.b.store(space, addr, rhs);
                Ok(())
            }
            _ => Err("unsupported assignment target".to_string()),
        }
    }

    /// Fills a RAM array slot with `init` in every element, using a byte-offset loop so
    /// the emitted code size is independent of the array length.
    fn lower_array_init(
        &mut self,
        name: &str,
        slot: StackSlot,
        ty: &str,
        init: &Expr,
    ) -> Result<(), String> {
        let base = self.b.stack_addr(slot, IrType::Ptr { space: Space::Ram });
        self.fill_array(&format!("{}_{}", name, slot.0), base, ty, init)
    }

    /// Stores `init` into every element of the RAM array at `base`.
    fn fill_array(&mut self, key: &str, base: Value, ty: &str, init: &Expr) -> Result<(), String> {
        let elem_ty = IrType::from_decl(ty);
        let count = array_count(ty);
        if count == 0 {
            return Ok(());
        }
        let esz = elem_ty.bytes().max(1);
        let v = self.lower_expr(init, Some(elem_ty))?;
        let v = self.coerce_to(v, elem_ty);

        // Small arrays: unrolled stores (cheaper than a loop's overhead).
        if count <= 4 {
            for i in 0..count {
                let addr = if i == 0 {
                    base
                } else {
                    let off = self.b.iconst((i * esz) as i64, IrType::U16);
                    self.b
                        .binary(BinOp::Add, base, off, IrType::Ptr { space: Space::Ram })
                };
                self.b.store(Space::Ram, addr, v);
            }
            return Ok(());
        }

        // Loop over byte offsets 0, esz, 2*esz, ... < count*esz.
        let ity = IrType::U16;
        let ovar = self.b.intern_var(&format!("$arrinit_{}", key), ity);
        let zero = self.b.iconst(0, ity);
        self.b.def_var(ovar, zero);
        let endv = self.b.iconst((count * esz) as i64, ity);
        let step = self.b.iconst(esz as i64, ity);

        let header = self.b.create_block();
        let body = self.b.create_block();
        let exit = self.b.create_block();
        self.b.jump(header);

        self.b.switch_to_block(header);
        let off = self.b.use_var(ovar);
        let cond = self.b.icmp(Cond::Lt, off, endv);
        self.b.branch(cond, body, exit);

        self.b.seal_block(body);
        self.b.switch_to_block(body);
        let off_b = self.b.use_var(ovar);
        let addr = self
            .b
            .binary(BinOp::Add, base, off_b, IrType::Ptr { space: Space::Ram });
        self.b.store(Space::Ram, addr, v);
        let next = self.b.binary(BinOp::Add, off_b, step, ity);
        self.b.def_var(ovar, next);
        self.b.jump(header);

        self.b.seal_block(header);
        self.b.seal_block(exit);
        self.b.switch_to_block(exit);
        Ok(())
    }

    /// Places an EEPROM variable. Its initialiser is a compile-time constant that
    /// becomes the variable's bytes in the EEPROM image; nothing runs here, so
    /// the value the program last wrote survives a reset or power cycle.
    fn declare_eeprom(&mut self, name: &str, ty: &str, init: &Expr) -> Result<(), String> {
        let key = (self.fn_name.clone(), name.to_string());
        let existing = self.info.eeprom.borrow().syms.get(&key).cloned();
        let sym = match existing {
            Some(sym) => sym,
            None => {
                let ety = IrType::from_decl(ty);
                let v = self.const_value(init, ety).ok_or_else(|| {
                    format!(
                        "Semantic Error: the initializer of EEPROM variable '{}' must be a compile-time \
                         constant: it is the value programmed into the EEPROM with the chip (the .eep \
                         image), not one stored when the declaration runs",
                        name
                    )
                })?;
                if !literal_fits(v, ety) {
                    return Err(format!(
                        "Type Error: initializer {} of EEPROM variable '{}' does not fit in type '{}'",
                        v, name, ety
                    ));
                }
                let count = if ty.contains('[') { array_count(ty) } else { 1 };
                let mut lay = self.info.eeprom.borrow_mut();
                let addr = lay.image.len();
                let mut hex = String::new();
                for _ in 0..count {
                    for k in 0..ety.bytes().max(1) {
                        let b = ((v >> (8 * k)) & 0xFF) as u8;
                        lay.image.push(b);
                        hex.push_str(&format!("{:02X}", b));
                    }
                }
                let sym = format!("$eep:{}:{}", addr, hex);
                lay.syms.insert(key, sym.clone());
                sym
            }
        };
        self.eeprom_syms.insert(name.to_string(), sym);
        Ok(())
    }

    /// Gives every RAM file-scope variable its initial value as `@main` starts.
    /// The startup code has already cleared their storage, so zero initializers
    /// emit nothing unless `@main` can run again (it is called or address-taken).
    fn init_globals(&mut self) -> Result<(), String> {
        let globals: Vec<Global> = self.info.globals.iter().filter(|g| !g.ty.starts_with("flash ")).cloned().collect();
        for g in globals {
            let zero = matches!(g.init, Expr::Literal(0));
            if zero && !self.info.main_referenced {
                continue;
            }
            let base = self.base_addr(&g.name);
            if g.ty.contains('[') {
                self.fill_array(&format!("glob_{}", g.name), base, &g.ty, &g.init)?;
            } else {
                let it = IrType::from_decl(&g.ty);
                let v = self.lower_expr(&g.init, Some(it))?;
                let v = self.coerce_to(v, it);
                self.b.store(Space::Ram, base, v);
            }
        }
        Ok(())
    }

    fn lower_conditional(
        &mut self,
        cond: &Expr,
        then_block: &[Stmt],
        else_block: Option<&[Stmt]>,
    ) -> Result<(), String> {
        let c = self.lower_cond(cond)?;
        let then_b = self.b.create_block();
        let else_b = self.b.create_block();
        let merge = self.b.create_block();
        let else_target = if else_block.is_some() { else_b } else { merge };
        self.b.branch(c, then_b, else_target);

        // then
        self.b.seal_block(then_b);
        self.b.switch_to_block(then_b);
        self.lower_block(then_block)?;
        if !self.b.is_filled(self.b.current_block()) {
            self.b.jump(merge);
        }

        // else
        if let Some(eb) = else_block {
            self.b.seal_block(else_b);
            self.b.switch_to_block(else_b);
            self.lower_block(eb)?;
            if !self.b.is_filled(self.b.current_block()) {
                self.b.jump(merge);
            }
        } else {
            // else_b unused; seal it so finalize is well-formed (no preds).
            self.b.seal_block(else_b);
        }

        self.b.seal_block(merge);
        self.b.switch_to_block(merge);
        Ok(())
    }

    fn lower_loop_range(
        &mut self,
        start: &Expr,
        end: &Expr,
        var_name: &str,
        body: &[Stmt],
    ) -> Result<(), String> {
        let ity = IrType::U16;
        self.var_decl.insert(var_name.to_string(), "u16".to_string());
        let var = self.b.intern_var(var_name, ity);

        // -O3: fully unroll short loops with constant bounds and a small body.
        if let Some((lo, hi)) = self.unroll_bounds(start, end, body) {
            self.loop_depth += 1;
            for k in lo..hi {
                let kv = self.b.iconst(k, ity);
                self.b.def_var(var, kv);
                let r = self.lower_block(body);
                if r.is_err() {
                    self.loop_depth -= 1;
                    return r;
                }
                if self.b.is_filled(self.b.current_block()) {
                    // The body returned unconditionally: later iterations never run.
                    let dead = self.b.create_block();
                    self.b.seal_block(dead);
                    self.b.switch_to_block(dead);
                    break;
                }
            }
            self.loop_depth -= 1;
            return Ok(());
        }

        let s = self.lower_expr(start, Some(ity))?;
        let s = self.coerce_to(s, ity);
        self.b.def_var(var, s);
        // End bound is loop-invariant; compute once before the header. Widen to the
        // induction width so the header comparison is u16-vs-u16.
        let e = self.lower_expr(end, Some(ity))?;
        let e = self.coerce_to(e, ity);

        let header = self.b.create_block();
        let bodyb = self.b.create_block();
        let exit = self.b.create_block();
        self.b.jump(header);
        // header left open (back-edge pending).

        self.b.switch_to_block(header);
        let iv = self.b.use_var(var);
        let cond = self.b.icmp(Cond::Lt, iv, e);
        self.b.branch(cond, bodyb, exit);

        self.b.seal_block(bodyb);
        self.b.switch_to_block(bodyb);
        self.loop_depth += 1;
        let r = self.lower_block(body);
        self.loop_depth -= 1;
        r?;
        if !self.b.is_filled(self.b.current_block()) {
            let iv2 = self.b.use_var(var);
            let one = self.b.iconst(1, ity);
            let next = self.b.binary(BinOp::Add, iv2, one, ity);
            self.b.def_var(var, next);
            self.b.jump(header);
        }

        self.b.seal_block(header);
        self.b.seal_block(exit);
        self.b.switch_to_block(exit);
        Ok(())
    }

    /// Constant bounds of a range loop worth unrolling at `-O3`: at most
    /// `UNROLL_MAX_TRIPS` iterations, no nested loop, and a body small enough that
    /// the unrolled copy stays under `UNROLL_MAX_STMTS` statements.
    fn unroll_bounds(&self, start: &Expr, end: &Expr, body: &[Stmt]) -> Option<(i64, i64)> {
        const UNROLL_MAX_TRIPS: i64 = 8;
        const UNROLL_MAX_STMTS: i64 = 64;
        if super::mid::OPT_LEVEL.load(std::sync::atomic::Ordering::Relaxed) < 3 || super::mid::size_mode() {
            return None;
        }
        let (Expr::Literal(lo), Expr::Literal(hi)) = (start, end) else { return None };
        let (lo, hi) = (*lo as i64, *hi as i64);
        if hi <= lo || hi - lo > UNROLL_MAX_TRIPS || lo < 0 {
            return None;
        }
        fn count(stmts: &[Stmt]) -> Option<i64> {
            let mut n = 0;
            for st in stmts {
                n += match st {
                    Stmt::LoopRange { .. } | Stmt::LoopInfinite { .. } => return None,
                    Stmt::Line(_) => 0,
                    Stmt::Conditional { then_block, else_block, .. } => {
                        1 + count(then_block)? + match else_block {
                            Some(e) => count(e)?,
                            None => 0,
                        }
                    }
                    Stmt::Switch { cases, default, .. } => {
                        let mut c = 1;
                        for (_, b) in cases {
                            c += count(b)?;
                        }
                        if let Some(d) = default {
                            c += count(d)?;
                        }
                        c
                    }
                    _ => 1,
                };
            }
            Some(n)
        }
        let n = count(body)?;
        if n * (hi - lo) > UNROLL_MAX_STMTS {
            return None;
        }
        Some((lo, hi))
    }

    fn lower_loop_infinite(&mut self, body: &[Stmt]) -> Result<(), String> {
        let header = self.b.create_block();
        self.b.jump(header);
        self.b.switch_to_block(header);
        self.loop_depth += 1;
        let r = self.lower_block(body);
        self.loop_depth -= 1;
        r?;
        if !self.b.is_filled(self.b.current_block()) {
            self.b.jump(header);
        }
        self.b.seal_block(header);
        // Code after an infinite loop is unreachable; continue in a fresh sealed block.
        let dead = self.b.create_block();
        self.b.seal_block(dead);
        self.b.switch_to_block(dead);
        Ok(())
    }

    fn lower_switch(
        &mut self,
        expr: &Expr,
        cases: &[(Expr, Vec<Stmt>)],
        default: Option<&[Stmt]>,
    ) -> Result<(), String> {
        let sty = self.expr_ty(expr, None);
        let subject = self.lower_expr(expr, Some(sty))?;
        let merge = self.b.create_block();

        for (case_expr, case_body) in cases {
            let cv = self.lower_expr(case_expr, Some(sty))?;
            let cv = self.coerce_to(cv, sty);
            let eq = self.b.icmp(Cond::Eq, subject, cv);
            let case_b = self.b.create_block();
            let next_b = self.b.create_block();
            self.b.branch(eq, case_b, next_b);

            self.b.seal_block(case_b);
            self.b.switch_to_block(case_b);
            self.lower_block(case_body)?;
            if !self.b.is_filled(self.b.current_block()) {
                self.b.jump(merge);
            }

            self.b.seal_block(next_b);
            self.b.switch_to_block(next_b);
        }

        if let Some(db) = default {
            self.lower_block(db)?;
        }
        if !self.b.is_filled(self.b.current_block()) {
            self.b.jump(merge);
        }
        self.b.seal_block(merge);
        self.b.switch_to_block(merge);
        Ok(())
    }

    // ---- expressions ----

    /// Lowers an expression that is used purely for effect (e.g. a call statement).
    fn lower_expr_effect(&mut self, e: &Expr) -> Result<(), String> {
        match e {
            Expr::Call { .. } => {
                self.lower_call(e, IrType::Void)?;
                Ok(())
            }
            _ => {
                // Evaluate and discard.
                let _ = self.lower_expr(e, None)?;
                Ok(())
            }
        }
    }

    /// Lowers a condition expression to a `Bool` value.
    fn lower_cond(&mut self, e: &Expr) -> Result<Value, String> {
        match e {
            Expr::BinOp { left, op, right } if is_cmp(op) => {
                let lt = self.expr_ty(left, None);
                let rt = self.expr_ty(right, None);
                let cty = join_ty(lt, rt);
                let l = self.lower_expr(left, Some(cty))?;
                let r = self.lower_expr(right, Some(cty))?;
                let l = self.coerce_to(l, cty);
                let r = self.coerce_to(r, cty);
                // The comparison is signed exactly when the common type is: an
                // `icmp` takes its signedness from its left operand, so give both
                // operands the common type (`$u8 < $i8` must not compare unsigned
                // just because the unsigned operand happens to be on the left).
                let l = self.retype(l, cty);
                let r = self.retype(r, cty);
                Ok(self.b.icmp(cmp_cond(op).unwrap(), l, r))
            }
            Expr::BinOp { left, op, right } if op == "&&" || op == "||" => {
                self.lower_short_circuit(left, right, op == "&&")
            }
            Expr::UnaryOp { op, expr } if op == "!" => {
                let v = self.lower_cond(expr)?;
                Ok(self.b.unary(UnOp::LogicalNot, v, IrType::Bool))
            }
            _ => {
                // Truthiness: value != 0.
                let ty = self.expr_ty(e, None);
                let v = self.lower_expr(e, Some(ty))?;
                let zero = self.b.iconst(0, ty);
                Ok(self.b.icmp(Cond::Ne, v, zero))
            }
        }
    }

    fn lower_short_circuit(&mut self, left: &Expr, right: &Expr, is_and: bool) -> Result<Value, String> {
        let lhs = self.lower_cond(left)?;
        let rhs_b = self.b.create_block();
        let const_b = self.b.create_block();
        let merge = self.b.create_block();
        let tmp_name = format!("$__sc{}", self.temp_id);
        self.temp_id += 1;
        let tmp = self.b.intern_var(&tmp_name, IrType::Bool);

        // The current block is not sealed here: it may be a loop header whose
        // back edge is still to come (sealing it early drops that edge's phi
        // operands). Its creator seals it once all predecessors are known.
        if is_and {
            self.b.branch(lhs, rhs_b, const_b);
        } else {
            self.b.branch(lhs, const_b, rhs_b);
        }
        self.b.seal_block(rhs_b);
        self.b.seal_block(const_b);

        self.b.switch_to_block(rhs_b);
        let rhs = self.lower_cond(right)?;
        self.b.def_var(tmp, rhs);
        self.b.jump(merge);
        self.b.seal_block(rhs_b);

        self.b.switch_to_block(const_b);
        let k = self.b.iconst(if is_and { 0 } else { 1 }, IrType::Bool);
        self.b.def_var(tmp, k);
        self.b.jump(merge);
        self.b.seal_block(const_b);

        self.b.switch_to_block(merge);
        self.b.seal_block(merge);
        Ok(self.b.use_var(tmp))
    }

    /// Implicit narrowing (e.g. a u16 value assigned to a u8 target) truncates to the
    /// low byte(s) at runtime. That is defined behavior (see docs: reference/types),
    /// but it is easy to hit by accident in a plain `$a -> $b` assignment where no
    /// type is visible at the site, so each narrowed target warns once. Declarations
    /// (`ram imut $x: u8 = <wider expr>`) never warn: the narrower type written at
    /// the site IS the language's explicit-conversion idiom. Also exempt: literals
    /// (range-checked against the target type instead) and expressions that provably
    /// fit the target width (`$u16 & 0xFF`, `$u16 >> 8`, `$u16 % 10`, ...).
    fn warn_if_narrowing(&mut self, target: &Expr, expr: &Expr, tty: IrType) {
        if matches!(expr, Expr::Literal(_) | Expr::FloatLiteral(_)) {
            return;
        }
        let sty = self.expr_ty(expr, None);
        if !matches!(sty, IrType::Int { frac: 0, .. }) || !matches!(tty, IrType::Int { frac: 0, .. }) {
            return;
        }
        if sty.bytes() <= tty.bytes() {
            return;
        }
        if self.expr_max_bits(expr) <= u32::from(tty.bytes()) * 8 {
            return;
        }
        let desc = match assign_base_var(target) {
            Some(base) => base.to_string(),
            None => return,
        };
        if self.narrow_warned.insert(desc.clone()) {
            self.warnings.push(format!(
                "implicit narrowing from {} to {} in assignment to '{}' in function '{}'; the value is truncated (state the intent with a typed declaration `ram imut $x: {} = ...`, a mask `& 0xFF`, or a division `/ 256`)",
                sty, tty, desc, self.fn_name, tty
            ));
        }
    }

    /// Conservative upper bound on the significant bits of an expression's value,
    /// used only to suppress the narrowing warning when the value provably fits.
    fn expr_max_bits(&self, e: &Expr) -> u32 {
        let full = |s: &Self, e: &Expr| u32::from(s.expr_ty(e, None).bytes()) * 8;
        match e {
            Expr::Literal(v) => {
                if *v < 0 {
                    16
                } else {
                    32 - (*v as u32).leading_zeros()
                }
            }
            Expr::BinOp { left, op, right } => {
                let lb = self.expr_max_bits(left);
                let rb = self.expr_max_bits(right);
                match op.as_str() {
                    "&" => lb.min(rb),
                    "|" | "^" => lb.max(rb),
                    ">>" => match &**right {
                        Expr::Literal(n) if *n >= 0 => lb.saturating_sub(*n as u32),
                        _ => lb,
                    },
                    // Division by a power-of-two literal drops that many bits.
                    "/" => match &**right {
                        Expr::Literal(n) if *n > 0 && (*n & (*n - 1)) == 0 => {
                            lb.saturating_sub((*n as u32).trailing_zeros())
                        }
                        _ => lb,
                    },
                    // The remainder is strictly below the divisor.
                    "%" => match &**right {
                        Expr::Literal(n) if *n > 0 => 32 - ((*n as u32) - 1).leading_zeros(),
                        _ => lb.min(rb),
                    },
                    _ => full(self, e),
                }
            }
            _ => full(self, e),
        }
    }

    fn lower_expr(&mut self, e: &Expr, expected: Option<IrType>) -> Result<Value, String> {
        match e {
            Expr::Literal(v) => {
                let ty = self.expr_ty(e, expected);
                if !literal_fits(i64::from(*v), ty) {
                    return Err(format!(
                        "Type Error: literal {} does not fit in type '{}' in function '{}'",
                        v, ty, self.fn_name
                    ));
                }
                Ok(self.b.iconst(*v as i64, ty))
            }
            Expr::FloatLiteral(v) => {
                let ty = self.expr_ty(e, expected);
                let frac = ty.frac();
                let scaled = (*v * f64::from(1u32 << frac)).round() as i64;
                Ok(self.b.iconst(scaled, ty))
            }
            Expr::StringLit(s) => {
                // A string literal is the address of NUL-terminated data; isel emits the
                // data and resolves the symbol. Use a content-tagged symbol for now.
                Ok(self
                    .b
                    .symbol_addr(format!("$str:{}", s), IrType::Ptr { space: Space::Ram }))
            }
            Expr::AddrOf(inner) => self.lower_addr_of(inner),
            Expr::Deref(inner) => {
                let space = self.pointer_space(inner);
                let pointee = self.pointee_ty(inner);
                let addr = self.lower_expr(inner, Some(IrType::Ptr { space }))?;
                let addr = self.as_address(addr);
                Ok(self.b.load(space, addr, pointee))
            }
            Expr::VarRef(name) => self.lower_var_ref(name),
            Expr::BinOp { left, op, right } if op == "[]" => {
                let addr = self.array_elem_addr(left, right)?;
                let space = self.array_space(left);
                let ety = self.elem_ty(left);
                Ok(self.b.load(space, addr, ety))
            }
            Expr::BinOp { left, op, right } if is_cmp(op) || op == "&&" || op == "||" => {
                self.lower_cond(e).map(|v| {
                    let _ = (left, op, right);
                    v
                })
            }
            Expr::BinOp { left, op, right } => {
                let ty = self.expr_ty(e, expected);
                let l = self.lower_expr(left, Some(ty))?;
                let r = self.lower_expr(right, Some(ty))?;
                let l = self.coerce_to(l, ty);
                let r = self.coerce_to(r, ty);
                // Fixed-point `*`/`/` need Q-format scale correction (a 32-bit intermediate,
                // done by a runtime routine) ONLY when BOTH operands are fixed-point. When
                // one operand is a plain integer (e.g. `$q88 / 3`, `$q88 * 2`), it is a scale
                // by an integer = plain integer arithmetic on the raw value — NOT a Q-format
                // op (using the routine there would be off by 2^frac).
                let both_fixed = self.expr_ty(left, None).is_fixed()
                    && self.expr_ty(right, None).is_fixed();
                if both_fixed && (op == "*" || op == "/") {
                    if ty.width() == Width::W8 {
                        let wide_ty = IrType::I16;
                        let lw = self.coerce_to(l, wide_ty);
                        let rw = self.coerce_to(r, wide_ty);
                        let shift = self.b.iconst(ty.frac() as i64, wide_ty);
                        let wide = if op == "*" {
                            let prod = self.b.binary(BinOp::Mul, lw, rw, wide_ty);
                            self.b.binary(BinOp::Shr, prod, shift, wide_ty)
                        } else {
                            let num = self.b.binary(BinOp::Shl, lw, shift, wide_ty);
                            self.b.binary(BinOp::Div, num, rw, wide_ty)
                        };
                        return Ok(self.coerce_to(wide, ty));
                    }
                    if ty.width() != Width::W16 {
                        return Err("backend: unsupported fixed-point mul/div width".to_string());
                    }
                    let callee = if op == "*" { "@__fmul16" } else { "@__fdiv16" };
                    return self
                        .b
                        .call(callee, vec![l, r], ty)
                        .ok_or_else(|| "fixed-point routine returned void".to_string());
                }
                let bop = bin_op(op).ok_or_else(|| format!("unsupported binary op '{}'", op))?;
                // Pointer arithmetic is in element units: `$p + $i` on a `ptr ram u16`
                // advances by 2 * $i bytes.
                let mut r = r;
                if (op == "+" || op == "-")
                    && self.is_ptr_expr(left)
                    && !self.is_ptr_expr(right)
                {
                    let esz = self.pointee_ty(left).bytes().max(1) as i64;
                    if esz > 1 {
                        let k = self.b.iconst(esz, ty);
                        r = self.b.binary(BinOp::Mul, r, k, ty);
                    }
                }
                Ok(self.b.binary(bop, l, r, ty))
            }
            Expr::UnaryOp { op, expr } => {
                if op == "!" {
                    return self.lower_cond(e);
                }
                let ty = self.expr_ty(e, expected);
                let v = self.lower_expr(expr, Some(ty))?;
                let v = self.coerce_to(v, ty);
                let uop = match op.as_str() {
                    "-" => UnOp::Neg,
                    "~" => UnOp::Bnot,
                    _ => return Err(format!("unsupported unary op '{}'", op)),
                };
                Ok(self.b.unary(uop, v, ty))
            }
            Expr::Call { .. } => {
                let ty = self.expr_ty(e, expected);
                self.lower_call(e, ty)?
                    .ok_or_else(|| "void call used as a value".to_string())
            }
        }
    }

    fn lower_var_ref(&mut self, name: &str) -> Result<Value, String> {
        if name.starts_with('%') {
            return Ok(self.b.hw_read(hw_reg_name(name), self.var_ref_hw_ty(name)));
        }
        // A bare `@fn` in value position is almost always a missing `&`; there is no
        // implicit function-to-pointer decay.
        if name.starts_with('@') {
            if self.info.has_function(name) || is_intrinsic_function(name) {
                return Err(format!(
                    "Semantic Error: function '{}' used as a value; use '&{}' to take its address",
                    name, name
                ));
            }
            return Err(format!("Semantic Error: undefined function '{}'", name));
        }
        // A plain (non-`%`) named constant folds to its compile-time value, so a
        // bit mask or command word becomes an immediate operand instead of a load.
        if !name.starts_with('$') {
            if let Some(&val) = self.info.const_addr.get(name) {
                let ty = self
                    .info
                    .const_ty
                    .get(name)
                    .map(|t| IrType::from_decl(t))
                    .unwrap_or(IrType::U8);
                return Ok(self.b.iconst(val as i64, ty));
            }
            return Err(format!(
                "Semantic Error: undefined constant '{}' (no `const {}` is declared for the selected target)",
                name, name
            ));
        }
        if !self.var_decl.contains_key(name) {
            return Err(format!(
                "Semantic Error: undefined variable '{}' in function '{}'",
                name, self.fn_name
            ));
        }
        if self.slot_backed.contains(name) {
            // Arrays decay to their base address. Address-taken scalars live in a slot
            // too, but reading the variable must load the scalar value, not the slot
            // address (the address is produced only by explicit `&$var`).
            let space = self.var_space(name);
            let addr = self.base_addr(name);
            let is_array = self.var_decl.get(name).map_or(false, |d| d.contains('['));
            if is_array {
                return Ok(addr);
            }
            return Ok(self.b.load(space, addr, self.var_ty(name)));
        }
        let ty = self.var_ty(name);
        let var = self.b.intern_var(name, ty);
        Ok(self.b.use_var(var))
    }

    fn var_ref_hw_ty(&self, name: &str) -> IrType {
        let rest = name.strip_prefix('%').unwrap_or(name);
        self.info
            .const_ty
            .get(name)
            .or_else(|| self.info.const_ty.get(rest))
            .map(|t| IrType::from_decl(t))
            .unwrap_or(IrType::U8)
    }

    fn lower_addr_of(&mut self, inner: &Expr) -> Result<Value, String> {
        match inner {
            // `&@func` is the code address of a function (a function pointer), not a data
            // slot. It resolves to the function's word address in flash for indirect calls.
            Expr::VarRef(name) if name.starts_with('@') => {
                if is_intrinsic_function(name) {
                    return Err(format!(
                        "Semantic Error: cannot take address of intrinsic function '{}'",
                        name
                    ));
                }
                if !self.info.has_function(name) {
                    return Err(format!("Semantic Error: undefined function '{}'", name));
                }
                Ok(self
                    .b
                    .symbol_addr(name.clone(), IrType::Ptr { space: Space::Flash }))
            }
            Expr::VarRef(name) => {
                if !name.starts_with('$') {
                    return Err(format!(
                        "Semantic Error: cannot take address of '{}'; constants and hardware registers have no data address",
                        name
                    ));
                }
                if !self.var_decl.contains_key(name) {
                    return Err(format!(
                        "Semantic Error: undefined variable '{}' in function '{}'",
                        name, self.fn_name
                    ));
                }
                self.slot_backed.insert(name.clone());
                Ok(self.base_addr(name))
            }
            Expr::BinOp { left, op, right } if op == "[]" => self.array_elem_addr(left, right),
            _ => Err("address-of is only supported on variables and array elements".to_string()),
        }
    }

    fn array_space(&self, base: &Expr) -> Space {
        if let Expr::VarRef(name) = base {
            // A pointer is indexed in the space it points into.
            if self.var_decl.get(name).map_or(false, |d| d.starts_with("ptr ")) {
                return self.pointer_space(base);
            }
            return self.var_space(name);
        }
        Space::Ram
    }

    fn var_space(&self, name: &str) -> Space {
        if let Some(decl) = self.var_decl.get(name) {
            if decl.starts_with("flash ") {
                return Space::Flash;
            }
            if decl.starts_with("eeprom ") {
                return Space::Eeprom;
            }
            // String handles carry their storage as a suffix: `str flash` / `str ram`.
            if let Some(rest) = decl.strip_prefix("str ") {
                return super::types::space_from_str(rest.trim());
            }
        }
        Space::Ram
    }

    /// Computes the address of `base[index]` as `stack_addr(base) + index*elem_size`.
    fn array_elem_addr(&mut self, base: &Expr, index: &Expr) -> Result<Value, String> {
        let name = match base {
            Expr::VarRef(n) => n.clone(),
            _ => return Err("array indexing is only supported on named variables".to_string()),
        };
        if !name.starts_with('$') {
            return Err(format!(
                "Semantic Error: cannot index '{}'; only array or pointer variables ($) are indexable",
                name
            ));
        }
        if !self.var_decl.contains_key(&name) {
            return Err(format!(
                "Semantic Error: undefined variable '{}' in function '{}'",
                name, self.fn_name
            ));
        }
        let ety = self.elem_ty(base);
        let elem_size = ety.bytes().max(1);
        if let (Some(decl), Expr::Literal(k)) = (self.var_decl.get(&name), index) {
            let len = decl
                .split_once('[')
                .and_then(|(_, r)| r.trim_end_matches(']').trim().parse::<i64>().ok());
            if let Some(len) = len {
                if (*k as i64) < 0 || (*k as i64) >= len {
                    return Err(format!(
                        "Semantic Error: index {} is out of bounds for '{}' (length {}) in function '{}'",
                        k, name, len, self.fn_name
                    ));
                }
            }
        }

        // Base address: a named array is slot-backed; a pointer (or string) variable
        // holds an address, read like any other use of the variable (from its slot
        // when its own address is taken).
        let base_addr = if self.var_decl.get(&name).map_or(false, |d| d.contains('[')) {
            self.slot_backed.insert(name.clone());
            self.base_addr(&name)
        } else {
            let v = self.lower_var_ref(&name)?;
            self.as_address(v)
        };

        let idx = self.lower_expr(index, Some(IrType::U16))?;
        let idx16 = self.widen_to_u16(idx);
        let off = if elem_size == 1 {
            idx16
        } else {
            let sz = self.b.iconst(elem_size as i64, IrType::U16);
            self.b.binary(BinOp::Mul, idx16, sz, IrType::U16)
        };
        let space = self.array_space(base);
        Ok(self.b.binary(BinOp::Add, base_addr, off, IrType::Ptr { space }))
    }

    fn widen_to_u16(&mut self, v: Value) -> Value {
        self.coerce_to(v, IrType::U16)
    }

    /// Inserts a width cast so `v` matches `ty`'s width, which is required before any
    /// binary op or comparison whose operands must share a width (e.g. a u16 loop
    /// induction variable compared against a u8 bound). Widening sign-extends signed
    /// sources and zero-extends unsigned ones; narrowing truncates.
    /// Gives a same-width value the signedness of the location it is stored in, so a
    /// later widening, comparison or division sees the declared type (an `i8`
    /// expression stored in a `u8` variable zero-extends afterwards, not sign-extends).
    fn retype(&mut self, v: Value, ty: IrType) -> Value {
        let vt = self.b.f.value_type(v);
        let plain = |t: IrType| matches!(t, IrType::Int { frac: 0, .. });
        // A `bool` (a 0/1 byte) retypes like a `u8`.
        let src_ok = plain(vt) || vt == IrType::Bool;
        if vt == ty || !src_ok || !plain(ty) || vt.width() != ty.width() {
            return v;
        }
        if ty.width() == Width::W8 {
            let w = self.b.cast(CastOp::Zext, v, IrType::U16);
            self.b.cast(CastOp::Trunc, w, ty)
        } else {
            let z = self.b.iconst(0, ty);
            self.b.binary(BinOp::Xor, v, z, ty)
        }
    }

    /// An address operand of a load or store: dereferencing an 8-bit integer
    /// (e.g. `*@f()` where `@f` returns `u8`) reads at that value as a 16-bit
    /// address, converted like any u8 -> u16 widening. Addresses are 16 bits
    /// wide everywhere below the front end.
    fn as_address(&mut self, v: Value) -> Value {
        let vt = self.b.f.value_type(v);
        if vt.width() == Width::W8 {
            let w = if vt == IrType::Bool { IrType::U16 } else { IrType::Int { width: Width::W16, signed: vt.is_signed(), frac: 0 } };
            self.coerce_to(v, w)
        } else {
            v
        }
    }

    fn coerce_to(&mut self, v: Value, ty: IrType) -> Value {
        let vt = self.b.f.value_type(v);
        // Conversion to `bool` is a truth test, as in C and Rust: any nonzero
        // value becomes 1, so a `bool` location only ever holds 0 or 1.
        if ty == IrType::Bool && vt != IrType::Bool {
            let zero = self.b.iconst(0, vt);
            return self.b.icmp(Cond::Ne, v, zero);
        }
        if vt.width() == ty.width() {
            return v;
        }
        let op = if vt.width() == Width::W8 {
            if vt.is_signed() {
                CastOp::Sext
            } else {
                CastOp::Zext
            }
        } else {
            CastOp::Trunc
        };
        self.b.cast(op, v, ty)
    }

    fn lower_call(&mut self, e: &Expr, ret: IrType) -> Result<Option<Value>, String> {
        let (name, args) = match e {
            Expr::Call { name, args } => (name, args),
            _ => return Err("not a call".to_string()),
        };

        // Indirect call: `@$var(...)` carries the callee variable in the name.
        if let Some(var) = name.strip_prefix("@$") {
            // `@$table[]` carries the element index as its first argument.
            let (var, indexed) = match var.strip_suffix("[]") {
                Some(v) => (v, true),
                None => (var, false),
            };
            let vname = format!("${}", var);
            let (ptr, args) = if indexed {
                let elem = Expr::BinOp {
                    left: Box::new(Expr::VarRef(vname.clone())),
                    op: "[]".to_string(),
                    right: Box::new(args[0].clone()),
                };
                (self.lower_expr(&elem, Some(IrType::Ptr { space: Space::Flash }))?, &args[1..])
            } else {
                (self.lower_var_ref(&vname)?, &args[..])
            };
            // Coerce each argument to the parameter type of the `fn(...)` type.
            let ptys: Vec<IrType> = self
                .var_decl
                .get(&vname)
                .and_then(|d| fn_sig(d))
                .map(|(p, _)| p.iter().map(|t| IrType::from_decl(t)).collect())
                .unwrap_or_default();
            let mut avals = Vec::with_capacity(args.len());
            for (i, a) in args.iter().enumerate() {
                let v = match ptys.get(i) {
                    Some(&pty) => {
                        let v = self.lower_expr(a, Some(pty))?;
                        self.coerce_to(v, pty)
                    }
                    None => {
                        let aty = self.expr_ty(a, None);
                        self.lower_expr(a, Some(aty))?
                    }
                };
                avals.push(v);
            }
            return Ok(self.b.call_indirect(ptr, avals, ret));
        }

        // Coerce each argument to its declared parameter type, so a value that infers
        // narrower than the parameter (e.g. the literal 255 -> u8 passed to a u16 param)
        // is widened to fill the full argument register pair.
        if !self.info.is_direct_callee(name) {
            return Err(format!("Semantic Error: undefined function '{}'", name));
        }

        let param_tys = self.info.fn_params.get(name).cloned();
        if let Some(p) = &param_tys {
            if p.len() != args.len() {
                return Err(format!(
                    "Semantic Error: '{}' takes {} argument{}, but {} {} given in function '{}'",
                    name,
                    p.len(),
                    if p.len() == 1 { "" } else { "s" },
                    args.len(),
                    if args.len() == 1 { "was" } else { "were" },
                    self.fn_name
                ));
            }
        }
        let mut avals = Vec::with_capacity(args.len());
        for (i, a) in args.iter().enumerate() {
            // `@spm`'s first operand is the SPMCSR *address*, which the backend needs
            // as a compile-time literal. SPMCSR lives at a different address on
            // different parts, so std/boot.ik passes a per-device `const %SPM_CTRL_REG`
            // here. Resolve such a hardware-register constant to its declared address
            // instead of emitting a register read.
            if name == "@spm" && i == 0 {
                if let Expr::VarRef(reg) = a {
                    if reg.starts_with('%') {
                        let addr = *self.info.const_addr.get(reg).ok_or_else(|| {
                            format!("Intrinsic @spm: unknown hardware register constant '{}'", reg)
                        })?;
                        avals.push(self.b.iconst(addr as i64, IrType::U16));
                        continue;
                    }
                }
            }
            // `@burn`'s literal cycle count is consumed at compile time by the
            // backend (which chunks it into delay loops), so it may exceed the
            // 16-bit value range that applies to ordinary literals.
            if name == "@burn" && i == 0 {
                if let Expr::Literal(n) = a {
                    if *n < 0 {
                        return Err(
                            "Intrinsic @burn expects a non-negative cycle count".to_string()
                        );
                    }
                    avals.push(self.b.iconst(i64::from(*n), IrType::U16));
                    continue;
                }
            }
            let pty = param_tys
                .as_ref()
                .and_then(|p| p.get(i))
                .map(|t| IrType::from_decl(t));
            let aty = pty.unwrap_or_else(|| self.expr_ty(a, None));
            let v = self.lower_expr(a, Some(aty))?;
            let v = self.coerce_to(v, aty);
            avals.push(v);
        }
        // `@burn(N)` has two meanings chosen by the *source* form of its operand:
        // a literal is a cycle count, anything else an iteration count of a
        // 4-cycle loop. The optimizer may fold a variable operand into a constant
        // (e.g. after inlining), so the choice is fixed here, before any pass
        // runs, by lowering the non-literal form to the internal `@burn_loop`.
        if name == "@burn" && !matches!(args.first(), Some(Expr::Literal(_))) {
            return Ok(self.b.call("@burn_loop".to_string(), avals, ret));
        }
        Ok(self.b.call(name.clone(), avals, ret))
    }
}

// ----------------------------------------------------------------------------------
// AST pre-passes and small helpers
// ----------------------------------------------------------------------------------

/// Returns the base variable name an assignment writes to: the variable itself for a
/// plain `$x -> ...`, or the array's name for an element store `$a[i] -> ...`. Returns
/// `None` for pointer-deref stores (those concern the pointee, not the pointer's mutability).
fn assign_base_var(target: &Expr) -> Option<&str> {
    match target {
        Expr::VarRef(name) => Some(name),
        Expr::BinOp { left, op, .. } if op == "[]" => assign_base_var(left),
        _ => None,
    }
}

/// Collects the names of all `imut` (immutable) variables declared in `stmts`, recursing
/// into nested blocks. Mirrors `collect_decls`'s traversal.
fn collect_immutable(stmts: &[Stmt], out: &mut HashSet<String>) {
    for s in stmts {
        match s {
            Stmt::VarDecl { name, is_mut: false, .. } => {
                out.insert(name.clone());
            }
            Stmt::LoopRange { body, .. } | Stmt::LoopInfinite { body } => {
                collect_immutable(body, out);
            }
            Stmt::Conditional {
                then_block,
                else_block,
                ..
            } => {
                collect_immutable(then_block, out);
                if let Some(eb) = else_block {
                    collect_immutable(eb, out);
                }
            }
            Stmt::Switch { cases, default, .. } => {
                for (_, body) in cases {
                    collect_immutable(body, out);
                }
                if let Some(db) = default {
                    collect_immutable(db, out);
                }
            }
            _ => {}
        }
    }
}

fn collect_decls(stmts: &[Stmt], out: &mut HashMap<String, String>) {
    for s in stmts {
        match s {
            Stmt::VarDecl { name, ty, .. } => {
                out.insert(name.clone(), ty.clone());
            }
            Stmt::LoopRange { var_name, body, .. } => {
                out.insert(var_name.clone(), "u16".to_string());
                collect_decls(body, out);
            }
            Stmt::LoopInfinite { body } => collect_decls(body, out),
            Stmt::Conditional {
                then_block,
                else_block,
                ..
            } => {
                collect_decls(then_block, out);
                if let Some(eb) = else_block {
                    collect_decls(eb, out);
                }
            }
            Stmt::Switch { cases, default, .. } => {
                for (_, body) in cases {
                    collect_decls(body, out);
                }
                if let Some(db) = default {
                    collect_decls(db, out);
                }
            }
            _ => {}
        }
    }
}

/// A variable must live in a stack slot if it is an array, or if its address is taken
/// anywhere (so it has a stable data-space address).
fn collect_slot_backed(stmts: &[Stmt], decls: &HashMap<String, String>, out: &mut HashSet<String>) {
    for (name, ty) in decls {
        if ty.contains('[') {
            out.insert(name.clone());
        }
    }
    walk_addr_taken_stmts(stmts, out);
}

fn walk_addr_taken_stmts(stmts: &[Stmt], out: &mut HashSet<String>) {
    for s in stmts {
        match s {
            Stmt::VarDecl { expr, .. } => walk_addr_taken_expr(expr, out),
            Stmt::Assign { expr, target, .. } => {
                walk_addr_taken_expr(expr, out);
                walk_addr_taken_expr(target, out);
            }
            Stmt::ExprStmt { expr } => walk_addr_taken_expr(expr, out),
            Stmt::Return { val: Some(e) } => walk_addr_taken_expr(e, out),
            Stmt::Conditional {
                cond,
                then_block,
                else_block,
            } => {
                walk_addr_taken_expr(cond, out);
                walk_addr_taken_stmts(then_block, out);
                if let Some(eb) = else_block {
                    walk_addr_taken_stmts(eb, out);
                }
            }
            Stmt::LoopRange {
                start, end, body, ..
            } => {
                walk_addr_taken_expr(start, out);
                walk_addr_taken_expr(end, out);
                walk_addr_taken_stmts(body, out);
            }
            Stmt::LoopInfinite { body } => walk_addr_taken_stmts(body, out),
            Stmt::Switch {
                expr,
                cases,
                default,
            } => {
                walk_addr_taken_expr(expr, out);
                for (ce, body) in cases {
                    walk_addr_taken_expr(ce, out);
                    walk_addr_taken_stmts(body, out);
                }
                if let Some(db) = default {
                    walk_addr_taken_stmts(db, out);
                }
            }
            _ => {}
        }
    }
}

fn walk_addr_taken_expr(e: &Expr, out: &mut HashSet<String>) {
    match e {
        Expr::AddrOf(inner) => {
            // &$x or &$arr[i]
            match &**inner {
                Expr::VarRef(name) => {
                    out.insert(name.clone());
                }
                Expr::BinOp { left, op, .. } if op == "[]" => {
                    if let Expr::VarRef(name) = &**left {
                        out.insert(name.clone());
                    }
                }
                _ => {}
            }
            walk_addr_taken_expr(inner, out);
        }
        Expr::Deref(inner) => walk_addr_taken_expr(inner, out),
        Expr::UnaryOp { expr, .. } => walk_addr_taken_expr(expr, out),
        Expr::BinOp { left, right, .. } => {
            walk_addr_taken_expr(left, out);
            walk_addr_taken_expr(right, out);
        }
        Expr::Call { args, .. } => {
            for a in args {
                walk_addr_taken_expr(a, out);
            }
        }
        _ => {}
    }
}

/// True when integer literal `v` is representable in `ty`'s bit width. Both
/// interpretations of the bit pattern are accepted — `u8 = -15` stores 0xF1 and
/// `i8 = 0xFF` stores -1 (two's complement storage, see test_literals) — so only
/// values that do not fit in the width at all are rejected. Fixed-point types are
/// exempt: an integer literal there is a raw-value operand (see the fixed-point
/// mul/div note in `lower_expr`).
/// Value of a compile-time constant initializer (`5`, `-5`, `'A'`, `1.5`, a
/// value constant).
fn const_init(e: &Expr, ty: IrType, consts: &HashMap<String, i32>) -> Option<i64> {
    match e {
        Expr::Literal(v) => Some(i64::from(*v)),
        Expr::FloatLiteral(f) => Some((*f * f64::from(1u32 << ty.frac())).round() as i64),
        Expr::UnaryOp { op, expr } if op == "-" => const_init(expr, ty, consts).map(|v| -v),
        Expr::UnaryOp { op, expr } if op == "~" => const_init(expr, ty, consts).map(|v| !v),
        Expr::VarRef(name) if !name.starts_with('$') && !name.starts_with('%') && !name.starts_with('@') => {
            consts.get(name).map(|&v| i64::from(v))
        }
        _ => None,
    }
}

fn literal_fits(v: i64, ty: IrType) -> bool {
    match ty {
        IrType::Int { width, frac: 0, .. } => {
            let bits = match width {
                Width::W8 => 8,
                Width::W16 => 16,
            };
            v >= -(1i64 << (bits - 1)) && v < (1i64 << bits)
        }
        _ => true,
    }
}

/// EEPROM address of an EEPROM variable's data symbol (`$eep:<addr>:<hex>`).
pub fn eeprom_symbol_addr(sym: &str) -> Option<u16> {
    sym.strip_prefix("$eep:")?.split(':').next()?.parse().ok()
}

/// Data symbol of a RAM file-scope variable.
pub fn global_symbol(name: &str, ty: &str) -> String {
    format!("$glob:{}:{}", name, decl_byte_size(ty))
}

pub fn decl_byte_size(decl: &str) -> u16 {
    let core = strip_storage(decl);
    if let Some(open) = core.find('[') {
        let base = &core[..open];
        let count: u16 = core[open + 1..]
            .trim_end_matches(']')
            .trim()
            .parse()
            .unwrap_or(1);
        return count.max(1) * IrType::from_decl(base).bytes().max(1);
    }
    IrType::from_decl(core).bytes().max(1)
}

/// Element count of an array type like `u8[8]` (1 if not an array).
fn array_count(ty: &str) -> u16 {
    let core = strip_storage(ty);
    if let Some(open) = core.find('[') {
        core[open + 1..]
            .trim_end_matches(']')
            .trim()
            .parse()
            .unwrap_or(1)
    } else {
        1
    }
}

fn strip_storage(ty: &str) -> &str {
    if let Some(r) = ty.strip_prefix("flash ") {
        r
    } else if let Some(r) = ty.strip_prefix("eeprom ") {
        r
    } else {
        ty
    }
}

fn hw_reg_name(name: &str) -> String {
    name.strip_prefix('%').unwrap_or(name).to_string()
}

fn is_cmp(op: &str) -> bool {
    matches!(op, "==" | "!=" | "<" | ">" | "<=" | ">=")
}

fn is_cmp_or_logical(op: &str) -> bool {
    is_cmp(op) || op == "&&" || op == "||"
}

fn cmp_cond(op: &str) -> Option<Cond> {
    Some(match op {
        "==" => Cond::Eq,
        "!=" => Cond::Ne,
        "<" => Cond::Lt,
        "<=" => Cond::Le,
        ">" => Cond::Gt,
        ">=" => Cond::Ge,
        _ => return None,
    })
}

fn bin_op(op: &str) -> Option<BinOp> {
    Some(match op {
        "+" => BinOp::Add,
        "-" => BinOp::Sub,
        "*" => BinOp::Mul,
        "/" => BinOp::Div,
        "%" => BinOp::Rem,
        "&" => BinOp::And,
        "|" => BinOp::Or,
        "^" => BinOp::Xor,
        "<<" => BinOp::Shl,
        ">>" => BinOp::Shr,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    fn lower_src(src: &str) -> Result<Vec<IrFunction>, String> {
        let toks = Lexer::new(src).tokenize().expect("lex");
        let ast = Parser::new(toks).parse().expect("parse");
        lower_program(&ast, &all_function_names(&ast), &mut Vec::new())
    }

    fn lower_err(src: &str) -> String {
        match lower_src(src) {
            Ok(_) => panic!("expected lowering to fail"),
            Err(err) => err,
        }
    }

    fn count_insts(f: &IrFunction, pred: impl Fn(&InstData) -> bool) -> usize {
        f.blocks().into_iter().map(|b| f.block_insts(b).iter().filter(|&&i| pred(f.inst_data(i))).count()).sum()
    }

    #[test]
    fn file_scope_variables_are_memory_symbols() {
        let fs = lower_src(
            "target atmega328p\nram mut $n: u16 = 7\n@inc() {\n    1 ->+ $n\n}\n@main {\n    @inc()\n    loop * {}\n}\n",
        )
        .unwrap();
        let inc = fs.iter().find(|f| f.name == "@inc").unwrap();
        // No stack slot: the variable is the file-scope symbol, loaded and stored.
        assert_eq!(inc.stack_slots().count(), 0);
        assert_eq!(count_insts(inc, |d| matches!(d, InstData::SymbolAddr(s) if s == "$glob:$n:2")), 2);
        assert_eq!(count_insts(inc, |d| matches!(d, InstData::Load { .. })), 1);
        assert_eq!(count_insts(inc, |d| matches!(d, InstData::Store { .. })), 1);
        // @main gives it its initial value before its first statement.
        let main = fs.iter().find(|f| f.name == "@main").unwrap();
        assert_eq!(count_insts(main, |d| matches!(d, InstData::Store { .. })), 1);
    }

    #[test]
    fn eeprom_variables_are_image_data_not_runtime_stores() {
        let src = "target atmega328p\n@f() -> u8 {\n    eeprom mut $c: u8 = 7\n    1 ->+ $c\n    return $c\n}\n@main {\n    eeprom mut $w: u16[2] = 0x0102\n    ram mut $x: u8 = @f()\n    loop * {}\n}\n";
        let toks = Lexer::new(src).tokenize().unwrap();
        let ast = Parser::new(toks).parse().unwrap();
        let (fs, image) = lower_program_full(&ast, &all_function_names(&ast), &mut Vec::new()).unwrap();
        // Laid out in lowering order: @f's counter, then @main's array.
        assert_eq!(image, vec![7, 0x02, 0x01, 0x02, 0x01]);
        let f = fs.iter().find(|f| f.name == "@f").unwrap();
        // One read-modify-write; the declaration itself stores nothing.
        assert_eq!(count_insts(f, |d| matches!(d, InstData::Store { space: Space::Eeprom, .. })), 1);
        assert_eq!(count_insts(f, |d| matches!(d, InstData::Load { space: Space::Eeprom, .. })), 2);
        let e = lower_err("target atmega328p\n@main {\n    ram mut $a: u8 = 1\n    eeprom mut $c: u8 = $a\n    loop * {}\n}\n");
        assert!(e.contains("EEPROM variable '$c' must be a compile-time"), "{}", e);
    }

    #[test]
    fn rejects_bad_file_scope_variables() {
        let e = lower_err("target atmega328p\nram mut $n: u8 = 1\n@main {\n    ram mut $n: u8 = 2\n    loop * {}\n}\n");
        assert!(e.contains("already declared in this scope (at file scope, line 2)"), "{}", e);
        let e = lower_err("target atmega328p\nram mut $n: u8 = 1\n@f($n: u8) {\n}\n@main {\n    loop * {}\n}\n");
        assert!(e.contains("at file scope, line 2"), "{}", e);
        let e = lower_err("target atmega328p\nram mut $n: u8 = 1\nram mut $n: u8 = 2\n@main {\n    loop * {}\n}\n");
        assert!(e.contains("declared twice"), "{}", e);
        let e = lower_err("target atmega328p\nram mut $n: u8 = 300\n@main {\n    loop * {}\n}\n");
        assert!(e.contains("does not fit"), "{}", e);
        let e = lower_err("target atmega328p\nram str $s = \"hi\"\n@main {\n    loop * {}\n}\n");
        assert!(e.contains("file-scope string"), "{}", e);
    }

    #[test]
    fn rejects_undefined_direct_call() {
        let err = lower_err("target atmega328p\n@main { @missing() }\n");
        assert!(
            err.contains("undefined function '@missing'"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn rejects_undefined_function_address() {
        let err = lower_err(
            "target atmega328p\n@main {\n  ram mut $fp: fn() = &@missing\n}\n",
        );
        assert!(
            err.contains("undefined function '@missing'"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn nested_block_error_carries_its_line_once() {
        // The error passes through the loop body's and the function body's
        // statement lists; only the innermost one appends the line.
        let err = lower_err("target atmega328p\n@main {\n    loop * {\n        break\n    }\n}\n");
        assert_eq!(err.matches("(line 4)").count(), 1, "unexpected error: {}", err);
    }

    #[test]
    fn allows_declared_functions_and_intrinsics() {
        lower_src(
            "target atmega328p\n@callee() { }\n@main { @callee() @nop() @burn(1) }\n",
        )
        .expect("declared functions and intrinsics should lower");
    }

    #[test]
    fn rejects_undefined_variable_read() {
        let err = lower_err(
            "target atmega328p\nconst %PORTB: u8 = 0x25\n@main {\n  $typo -> %PORTB\n}\n",
        );
        assert!(
            err.contains("undefined variable '$typo'"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn rejects_undefined_variable_write() {
        let err = lower_err("target atmega328p\n@main {\n  5 -> $typo\n}\n");
        assert!(
            err.contains("undefined variable '$typo'"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn rejects_undefined_constant() {
        let err = lower_err(
            "target atmega328p\nconst %PORTB: u8 = 0x25\n@main {\n  NO_SUCH_MASK -> %PORTB\n}\n",
        );
        assert!(
            err.contains("undefined constant 'NO_SUCH_MASK'"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn rejects_undefined_variable_address_and_index() {
        let err = lower_err(
            "target atmega328p\n@main {\n  ram ptr u8 $p = &$ghost\n}\n",
        );
        assert!(err.contains("undefined variable '$ghost'"), "unexpected error: {}", err);
        let err = lower_err(
            "target atmega328p\nconst %PORTB: u8 = 0x25\n@main {\n  $ghost[2] -> %PORTB\n}\n",
        );
        assert!(err.contains("undefined variable '$ghost'"), "unexpected error: {}", err);
    }

    #[test]
    fn rejects_assignment_to_constant() {
        let err = lower_err(
            "target atmega328p\nconst MASK: u8 = 3\n@main {\n  5 -> MASK\n}\n",
        );
        assert!(err.contains("cannot assign to 'MASK'"), "unexpected error: {}", err);
    }

    #[test]
    fn rejects_bare_function_reference() {
        let err = lower_err(
            "target atmega328p\nconst %PORTB: u8 = 0x25\n@f() -> u8 { return 1 }\n@main {\n  ram mut $x: u8 = 0\n  @f -> $x\n  $x -> %PORTB\n}\n",
        );
        assert!(
            err.contains("function '@f' used as a value"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn rejects_out_of_range_literal() {
        let err = lower_err("target atmega328p\n@main {\n  ram mut $x: u8 = 300\n}\n");
        assert!(
            err.contains("literal 300 does not fit in type 'u8'"),
            "unexpected error: {}",
            err
        );
        let err = lower_err("target atmega328p\n@main {\n  ram mut $x: u16 = 70000\n}\n");
        assert!(
            err.contains("literal 70000 does not fit in type 'u16'"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn accepts_bit_pattern_literals() {
        // Two's-complement storage: `u8 = -15` (0xF1) and `i8 = 0xFF` (-1) are
        // deliberate idioms (see tests/compiler/test_literals.ik).
        lower_src(
            "target atmega328p\n@main {\n  ram mut $a: u8 = -15\n  ram mut $b: i8 = 0xFF\n  ram mut $c: u16 = 0xFFFF\n  ram mut $d: i16 = -32768\n}\n",
        )
        .expect("width-fitting literals should lower");
    }

    #[test]
    fn rejects_out_of_range_const() {
        let err = lower_err("target atmega328p\nconst MASK: u8 = 300\n@main { }\n");
        assert!(
            err.contains("constant 'MASK' value 300 does not fit"),
            "unexpected error: {}",
            err
        );
    }
}

/// Width/sign/frac join used for binary arithmetic result typing: widen to 16-bit if
/// either side is, prefer signed/fixed when present.
fn join_ty(a: IrType, b: IrType) -> IrType {
    let width = if a.width() == Width::W16 || b.width() == Width::W16 {
        Width::W16
    } else {
        Width::W8
    };
    let signed = a.is_signed() || b.is_signed();
    let frac = a.frac().max(b.frac());
    IrType::Int {
        width,
        signed,
        frac,
    }
}

/// Splits a canonical function-pointer type `fn(T1,T2)->R` into its parameter
/// type strings and optional return type (array suffixes are ignored).
fn fn_sig(decl: &str) -> Option<(Vec<String>, Option<String>)> {
    let rest = decl.trim().strip_prefix("fn(")?;
    let (mut depth, mut cur, mut params, mut end) = (0i32, String::new(), Vec::new(), None);
    for (i, ch) in rest.char_indices() {
        match ch {
            '(' => { depth += 1; cur.push(ch); }
            ')' if depth == 0 => { end = Some(i); break; }
            ')' => { depth -= 1; cur.push(ch); }
            ',' if depth == 0 => { params.push(cur.trim().to_string()); cur.clear(); }
            _ => cur.push(ch),
        }
    }
    let end = end?;
    if !cur.trim().is_empty() { params.push(cur.trim().to_string()); }
    let tail = rest[end + 1..].trim();
    let ret = tail.strip_prefix("->").map(|r| {
        let r = r.trim();
        match r.rfind('[') {
            Some(k) if r.ends_with(']') => r[..k].trim().to_string(),
            _ => r.to_string(),
        }
    });
    Some((params, ret))
}
