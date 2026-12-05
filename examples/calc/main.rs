use db::CalcStorage;
use ir::{Diagnostic, SourceProgram};

mod compile;
mod db;
mod ir;
mod parser;
mod type_check;

pub fn main() {
    let db: CalcStorage = Default::default();
    let source_program = SourceProgram::new(&db, String::new());
    compile::compile(&db, source_program);
    let diagnostics = compile::compile::accumulated::<Diagnostic>(&db, source_program);
    eprintln!("{diagnostics:?}");
}
