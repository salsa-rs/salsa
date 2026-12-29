//! Measures the cost of interleaving memo hits, interner hits, and field reads in one revision.
//! The timed loop fetches cached queries keyed by input, interned, and tracked structs
//! and reads fields from all three. It looks up 32 symbols between visits to the module
//! queries, exercising cache locality when Salsa accesses other ingredients between hits.

use std::fmt::Write;
use std::hint::black_box;

use salsa::{Database, DatabaseImpl};

fn main() {
    divan::main();
}

#[divan::bench]
fn interleaved_query_and_field_reads_same_revision(bencher: divan::Bencher) {
    let db = DatabaseImpl::default();
    let modules: Vec<_> = (0..32).map(|i| format!("module{i}")).collect();
    let mut names: Vec<_> = (0..32).map(|i| format!("var{i}")).collect();

    let mut source = String::new();
    for (i, name) in names.iter().enumerate() {
        let literal = if i % 2 == 0 { "1" } else { "\"hello\"" };
        writeln!(source, "{name} = {literal}").unwrap();
    }
    let files = modules
        .iter()
        .map(|module| File::new(&db, format!("{module}.py"), source.clone()))
        .collect();
    let project = Project::new(&db, files);

    // Read the symbols in a reproducible shuffled order.
    fastrand::Rng::with_seed(0).shuffle(&mut names);

    // Populate every memo and interned key before timing the same request again.
    inspect_symbols(&db, project, &modules, &names);
    bencher.bench_local(|| inspect_symbols(&db, project, &modules, &names));
}

fn inspect_symbols(db: &dyn Database, project: Project, modules: &[String], names: &[String]) {
    for module in modules {
        let file = resolve_module(db, project, ModuleName::new(db, module.as_str()));
        let scope = module_scope(db, file);

        for name in names {
            let symbol = Symbol::new(db, scope, Name::new(db, name.as_str()));
            let definition = resolve_symbol(db, symbol);
            let ty = inferred_type(db, definition);
            black_box((
                scope.file(db).path(db).as_str(),
                definition.line(db),
                ty.text(db).as_str(),
            ));
        }
    }
}

#[salsa::input]
struct File {
    #[returns(ref)]
    path: String,
    #[returns(ref)]
    source: String,
}

#[salsa::interned]
struct Name<'db> {
    #[returns(ref)]
    text: String,
}

#[salsa::input]
struct Project {
    #[returns(ref)]
    files: Vec<File>,
}

#[salsa::interned]
struct ModuleName<'db> {
    #[returns(ref)]
    text: String,
}

#[salsa::tracked(returns(copy))]
fn resolve_module<'db>(db: &'db dyn Database, project: Project, module: ModuleName<'db>) -> File {
    let name = module.text(db).as_str();
    *project
        .files(db)
        .iter()
        .find(|file| file.path(db).strip_suffix(".py") == Some(name))
        .unwrap()
}

#[salsa::tracked]
struct Scope<'db> {
    #[returns(copy)]
    file: File,
    #[tracked]
    #[returns(ref)]
    definitions: Vec<Definition<'db>>,
}

#[salsa::tracked]
struct Definition<'db> {
    #[returns(copy)]
    name: Name<'db>,
    #[tracked]
    #[returns(copy)]
    line: usize,
    #[tracked]
    #[returns(ref)]
    literal: String,
}

#[salsa::tracked(returns(copy))]
fn module_scope(db: &dyn Database, file: File) -> Scope<'_> {
    let definitions = file
        .source(db)
        .lines()
        .enumerate()
        .map(|(line, assignment)| {
            let (name, literal) = assignment.split_once(" = ").unwrap();
            Definition::new(db, Name::new(db, name), line + 1, literal.to_owned())
        })
        .collect();
    Scope::new(db, file, definitions)
}

#[salsa::interned]
struct Symbol<'db> {
    #[returns(copy)]
    scope: Scope<'db>,
    #[returns(copy)]
    name: Name<'db>,
}

#[salsa::tracked(returns(copy))]
fn resolve_symbol<'db>(db: &'db dyn Database, symbol: Symbol<'db>) -> Definition<'db> {
    let name = symbol.name(db);
    *symbol
        .scope(db)
        .definitions(db)
        .iter()
        .find(|def| def.name(db) == name)
        .unwrap()
}

#[salsa::tracked(returns(copy))]
fn inferred_type<'db>(db: &'db dyn Database, definition: Definition<'db>) -> Name<'db> {
    let ty = if definition.literal(db).starts_with('"') {
        "str"
    } else {
        "int"
    };
    Name::new(db, ty)
}
