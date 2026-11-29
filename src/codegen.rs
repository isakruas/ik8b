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

//! AVR backend entry point.
//!
//! The backend is split by compiler pipeline stage so changes stay localized:
//! model/state, SSA lowering, AVR emission, and final assembly are each maintained
//! in a dedicated file under `src/codegen/`.

use crate::parser::ASTNode;

// Target-independent SSA middle-end, emitted directly under `src/codegen/`.
mod types;
mod function;
mod builder;
mod build_ast;
mod opt;
pub mod mid;
mod interp;
mod mopt;
mod print;
mod mir;
mod isel;
mod mra;
mod mfin;
mod mpeep;
mod mrt;
mod backend;

mod model;
mod emitter;
mod pipeline;
mod assembler;

// `resolve_labels`/`resolve_labels_at` are part of the library surface (the
// IDE links them); inside the binary itself only `resolve_labels_for` is used.
#[allow(unused_imports)]
pub use assembler::{generate_intel_hex, generate_intel_hex_at, generate_intel_hex_bytes, resolve_labels, resolve_labels_at, resolve_labels_for};

pub use model::{CodeGenerator, Pass1Inst, TargetCore};

/// Lowers the whole program to SSA IR and returns its textual dump.
///
/// This drives the same SSA middle-end used by normal code generation, but stops before
/// AVR instruction selection. It is exposed through `--emit-ir` for development and
/// snapshot testing.
pub fn emit_ir_text(ast: &[ASTNode]) -> Result<String, String> {
    // Mirror the HEX build: lower only the functions reachable from @main (+ISRs),
    // so unreachable std helpers that reference target-specific constants cannot
    // abort IR emission. For @main-less snippets (dev/snapshot use) lower everything.
    let has_main = ast
        .iter()
        .any(|n| matches!(n, ASTNode::Func { name, .. } if name == "@main"));
    let wanted = if has_main {
        pipeline::reachable_functions(ast)
    } else {
        build_ast::all_function_names(ast)
    };
    let funcs = build_ast::lower_program(ast, &wanted, &mut Vec::new())?;
    let mut s = String::new();
    let names: Vec<String> = funcs.iter().map(|f| f.name.clone()).collect();
    let done = mid::run_program(funcs);
    for n in &names {
        if let Some(f) = done.get(n) {
            s.push_str(&print::print_function(f));
            s.push('\n');
        }
    }
    Ok(s)
}
