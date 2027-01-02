//! Checking a TypeScript class and lowering it to a script module.
//!
//! One pass does both: every expression is typed as it is lowered, against
//! the script type system and the native registry, so what compiles is
//! exactly what the VM verifier accepts. See the crate docs for the subset.

mod collections;
mod modules;

use std::collections::{BTreeMap, HashMap, HashSet};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrayExpression, ArrayExpressionElement, AssignmentOperator, AssignmentTarget,
    BinaryOperator, BindingPattern, Class, ClassElement, ClassHeritage, Declaration, Decorator,
    ExportDefaultDeclarationKind, Expression, ForStatementInit, FormalParameter, Function,
    LogicalOperator, MethodDefinitionKind, NewExpression, PropertyKey, SimpleAssignmentTarget,
    Statement, TSAccessibility, TSType, TSTypeName, TSTypeOperatorOperator, UnaryOperator,
    UpdateOperator, VariableDeclarationKind,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use pulsar_script_vm::module_builder::{
    binary_result, BuildError, FunctionBuilder, FunctionHandle, Local, ModuleBuilder,
};
use pulsar_script_vm::{
    BinOp, Constant, EventRef, Instr, Module, NativeRegistry, Param, Reg, ReplicateTo, RunsOn,
    SourceLoc, SubscriptionScope, Type, TypeRegistry, UnOp,
};

use crate::declarations::callable;
use crate::diagnostic::{Diagnostic, LineIndex};
use crate::suggest::meant;
use collections::{is_collection, Place};
pub use modules::Sources;
use modules::{Items, Refused};
use pulsar_script_vm::{ClassSchema, DeclaredField, TypeRegistry as Types};

/// The variable the engine fills with this object's first component of a class
/// (`pulsar_game::scripting::bind_class_slots`), as a Blueprint names it.
/// Values a tuple type or a constant may hold, those inside it counted. Each
/// alias or constant can name the one before it twice, which doubles it.
const MAX_PARTS: usize = 4096;

fn type_parts(ty: &Type) -> usize {
    match ty {
        Type::Tuple(items) => items.iter().map(type_parts).sum::<usize>() + 1,
        Type::List(element) => type_parts(element) + 1,
        Type::Map(_, value) => type_parts(value) + 2,
        _ => 1,
    }
}

/// [`type_parts`] of a constant; a long string counts for several.
fn constant_parts(constant: &Constant) -> usize {
    match constant {
        Constant::Tuple(items) | Constant::List { items, .. } => {
            items.iter().map(constant_parts).sum::<usize>() + 1
        }
        Constant::Map { entries, .. } => {
            entries
                .iter()
                .map(|(key, value)| constant_parts(key) + constant_parts(value))
                .sum::<usize>()
                + 1
        }
        Constant::Str(text) => text.len() / 256 + 1,
        _ => 1,
    }
}

const OWN_COMPONENT_PREFIX: &str = "__component:";

/// A class to compile.
pub struct ClassSource<'a> {
    /// The class's name: its directory name. The default-exported class
    /// must have the same name.
    pub class_name: &'a str,
    /// The source file's name, for diagnostics and debug info.
    pub file: &'a str,
    pub source: &'a str,
    /// The schema the class had when it last compiled, if it did.
    pub schema: Option<&'a ClassSchema>,
}

/// The result of compiling a class.
#[derive(Debug)]
pub struct Compiled {
    /// `None` if there is any error.
    pub module: Option<Module>,
    pub diagnostics: Vec<Diagnostic>,
    /// The schema to store next to the source. `Some` whenever the fields
    /// could be reconciled, even if the class has other errors.
    pub schema: Option<ClassSchema>,
    /// The imported files, by their path relative to `src`: the module depends
    /// on them as much as on the class's own file.
    pub imports: Vec<String>,
}

impl Compiled {
    fn failed(diagnostics: Vec<Diagnostic>, imports: Vec<String>) -> Self {
        Self {
            module: None,
            diagnostics,
            schema: None,
            imports,
        }
    }
}

/// Compile a class that imports nothing.
pub fn compile_class(src: &ClassSource<'_>, natives: &NativeRegistry) -> Compiled {
    let none = |_: &str| None;
    let sources = Sources {
        dir: "",
        read: &none,
    };
    compile_class_with(src, natives, &sources)
}

/// Check a file that classes import: the problems in it and in what it
/// imports. `file` is its path relative to `src`.
pub fn check_module(
    file: &str,
    source: &str,
    natives: &NativeRegistry,
    read: &dyn Fn(&str) -> Option<String>,
) -> Vec<Diagnostic> {
    // A class that only imports the file: everything in it is checked.
    let name = file.rsplit('/').next().unwrap_or(file);
    let import = format!("import {{}} from \"./{name}\";\nexport default class Check {{}}\n");
    let text = |path: &str| {
        if path == file {
            Some(source.to_owned())
        } else {
            read(path)
        }
    };
    let compiled = compile_class_with(
        &ClassSource {
            class_name: "Check",
            file: "class.ts",
            source: &import,
            schema: None,
        },
        natives,
        &Sources {
            dir: modules::folder(file),
            read: &text,
        },
    );
    compiled.diagnostics
}

/// Runs one step of a walk over the tree, on a new piece of stack when little is
/// left.
fn deeper<T>(step: impl FnOnce() -> T) -> T {
    stacker::maybe_grow(256 << 10, 4 << 20, step)
}

/// Compile a class that may import files of the project.
pub fn compile_class_with(
    src: &ClassSource<'_>,
    natives: &NativeRegistry,
    sources: &Sources<'_>,
) -> Compiled {
    // Before the allocator, which the trees borrow from along with these.
    let texts = modules::reachable(src.source, sources);
    let imports: Vec<String> = texts.keys().cloned().collect();
    let allocator = Allocator::default();
    let (parsed, errors) = modules::parse(&allocator, src.source);
    let lines = LineIndex::new(src.source);
    let mut cx = Cx::new(src, natives, lines);

    for (message, start, end) in errors {
        cx.err(Span::new(start, end), message);
    }
    if !cx.diagnostics.is_empty() {
        return Compiled::failed(cx.diagnostics, imports);
    }

    // The imported files, then the class's own.
    let mut trees = Vec::new();
    for (path, text) in &texts {
        let (program, errors) = modules::parse(&allocator, text);
        cx.enter(path, text);
        for (message, start, end) in errors {
            cx.err(Span::new(start, end), message);
        }
        trees.push((path, text, program));
    }
    if !cx.diagnostics.is_empty() {
        return Compiled::failed(cx.diagnostics, imports);
    }
    for (path, text, program) in &trees {
        cx.enter(path, text);
        cx.collect_module(path, text, &program.body);
    }
    cx.enter("", src.source);
    let Some(class) = cx.find_class(&parsed.body, sources.dir) else {
        return Compiled::failed(cx.diagnostics, imports);
    };
    let mut compiled = cx.compile(class);
    compiled.imports = imports;
    compiled
}

// ---- state ------------------------------------------------------------------

/// A field as the class declares it.
struct Field {
    name: String,
    ty: Type,
    default: Option<Constant>,
    renamed_from: Option<String>,
    replicate: Option<ReplicateTo>,
    /// `@dontSave`: a saved game leaves it out.
    dont_save: bool,
    /// The method `@onChange` names, and where it does.
    on_change: Option<(String, Span)>,
}

#[derive(Clone)]
struct MethodSig {
    handle: FunctionHandle,
    /// The module function's name.
    name: String,
    params: Vec<Type>,
    ret: Type,
    is_async: bool,
    /// Where a call of it runs in a multiplayer game, and whether one that got
    /// lost is sent again; `None` is where it is called.
    remote: Option<(RunsOn, bool)>,
    span: Span,
}

/// What one file declares beside the class.
struct Scope<'a, 'p> {
    text: &'a str,
    items: Items<'p>,
    functions: HashMap<String, MethodSig>,
    constants: HashMap<String, Constant>,
    /// The type aliases already resolved; `None` while one is being resolved,
    /// or when it could not be.
    types: HashMap<String, Option<Type>>,
    /// An imported name to the file and the name it has there.
    imported: HashMap<String, (String, String)>,
}

/// The function being lowered: the builder's function, and what only a
/// TypeScript method has.
struct Fx {
    b: FunctionBuilder,
    is_async: bool,
    /// A function outside the class: it has no `this`.
    outside: bool,
    /// The arrays and maps in locals that may not be changed, and why.
    shared: HashMap<Reg, &'static str>,
    /// Every local's name, to suggest one for a misspelling.
    names: HashSet<String>,
}

struct Cx<'a, 'p> {
    src: &'a ClassSource<'a>,
    /// The file being lowered: its path relative to `src` (empty for the
    /// class's own) and its text.
    file: String,
    text: &'a str,
    natives: &'a NativeRegistry,
    /// The class file's and every imported file's declarations, by path.
    scopes: BTreeMap<String, Scope<'a, 'p>>,
    fields: Vec<String>,
    lines: LineIndex,
    diagnostics: Vec<Diagnostic>,
    /// The module under construction: constants, imports, variables, functions.
    modb: ModuleBuilder<'a>,
    methods: HashMap<String, MethodSig>,
    /// `@ownComponent` fields: the field's name to its engine-bound variable.
    own_components: HashMap<String, (u32, Type)>,
}

type Val = (Reg, Type);

impl<'a, 'p> Cx<'a, 'p> {
    fn new(src: &'a ClassSource<'a>, natives: &'a NativeRegistry, lines: LineIndex) -> Self {
        Self {
            src,
            file: String::new(),
            text: src.source,
            natives,
            scopes: BTreeMap::new(),
            fields: Vec::new(),
            lines,
            diagnostics: Vec::new(),
            modb: ModuleBuilder::new(src.class_name, natives),
            methods: HashMap::new(),
            own_components: HashMap::new(),
        }
    }

    fn err(&mut self, span: Span, message: impl Into<String>) {
        let start = self.lines.position(self.text, span.start);
        let end = self.lines.position(self.text, span.end);
        let mut diagnostic = Diagnostic::spanning(message, start, end);
        diagnostic.file = (!self.file.is_empty()).then(|| self.file.clone());
        self.diagnostics.push(diagnostic);
    }

    /// Lower and report in the file `path` from here on.
    fn enter(&mut self, path: &str, text: &'a str) {
        self.file = path.to_owned();
        self.text = text;
        self.lines = LineIndex::new(text);
    }

    /// Whether `this` means nothing here: in a function outside the class.
    fn no_this(&mut self, f: &Fx, span: Span) -> bool {
        let outside = f.outside;
        if outside {
            self.err(
                span,
                "a function outside the class has no `this`: pass what it needs as a parameter",
            );
        }
        outside
    }

    fn unsupported(&mut self, span: Span, what: &str) {
        self.err(span, format!("{what} is not supported in script classes"));
    }

    /// A problem the builder found with the module (not with the source at one
    /// position).
    fn builder_error(&mut self, error: BuildError) {
        let message = match error {
            BuildError::TooManyRegisters => {
                "the method needs too many registers: split it up".to_owned()
            }
            other => format!("internal error: {other}"),
        };
        self.diagnostics.push(Diagnostic::error(message, 0, 0));
    }

    /// The value of a builder call, or the problem recorded.
    fn built<T>(&mut self, result: Result<T, BuildError>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.builder_error(error);
                None
            }
        }
    }

    // ---- finding the class ---------------------------------------------------

    fn scope(&mut self, path: &str, text: &'a str, items: Items<'p>) {
        self.scopes.insert(
            path.to_owned(),
            Scope {
                text,
                items,
                functions: HashMap::new(),
                constants: HashMap::new(),
                types: HashMap::new(),
                imported: HashMap::new(),
            },
        );
    }

    /// The declarations of an imported file, which holds nothing else.
    fn collect_module(&mut self, path: &str, text: &'a str, body: &'p [Statement<'p>]) {
        let mut items = Items::default();
        for statement in body {
            match items.take(statement, modules::folder(path)) {
                Ok(true) => {}
                Ok(false) => self.err(
                    statement.span(),
                    "an imported file holds functions, constants and types: a class is not imported, it is placed and reached with events",
                ),
                Err((span, message)) => self.err(span, message),
            }
        }
        self.scope(path, text, items);
    }

    fn find_class(&mut self, body: &'p [Statement<'p>], dir: &str) -> Option<&'p Class<'p>> {
        let mut found: Option<&'p Class<'p>> = None;
        let mut items = Items::default();
        for statement in body {
            let class = match statement {
                Statement::ExportDefaultDeclaration(e) => match &e.declaration {
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => Some(&**c),
                    _ => {
                        self.err(e.span, "only a class may be the default export");
                        None
                    }
                },
                Statement::ExportDeclaration(e) => match &e.declaration {
                    Declaration::ClassDeclaration(c) => Some(&**c),
                    Declaration::TSTypeAliasDeclaration(_)
                    | Declaration::TSInterfaceDeclaration(_) => {
                        self.take(&mut items, statement, dir);
                        None
                    }
                    _ => {
                        self.err(e.span, "only the script class may be exported: move what other classes use to a file of its own and import it");
                        None
                    }
                },
                Statement::ExportNamedDeclaration(e) => {
                    self.err(e.span, "only the script class may be exported");
                    None
                }
                Statement::ClassDeclaration(c) => Some(&**c),
                other => {
                    self.take(&mut items, other, dir);
                    None
                }
            };
            if let Some(class) = class {
                if found.is_some() {
                    self.err(class.span, "a script file declares exactly one class");
                } else {
                    found = Some(class);
                }
            }
        }
        if found.is_none() && self.diagnostics.is_empty() {
            self.diagnostics.push(Diagnostic::error(
                format!(
                    "no class found: declare `export default class {} {{ .. }}`",
                    self.src.class_name
                ),
                0,
                0,
            ));
        }
        self.scope("", self.src.source, items);
        found
    }

    fn take(&mut self, items: &mut Items<'p>, statement: &'p Statement<'p>, dir: &str) {
        let taken: Result<bool, Refused> = items.take(statement, dir);
        match taken {
            Ok(true) => {}
            Ok(false) => self.err(
                statement.span(),
                "only the script class, imports, functions, constants and types may appear at the top level",
            ),
            Err((span, message)) => self.err(span, message),
        }
    }

    // ---- imports, functions, constants -----------------------------------------

    /// Check every import and record where its names come from.
    fn link_imports(&mut self) {
        let paths: Vec<String> = self.scopes.keys().cloned().collect();
        for path in &paths {
            let text = self.scopes[path].text;
            self.enter(path, text);
            let imports =
                std::mem::take(&mut self.scopes.get_mut(path).expect("listed").items.imports);
            for import in imports {
                let Some(target) = import.path else {
                    continue;
                };
                if !self.scopes.contains_key(&target) {
                    self.err(import.span, format!("there is no file `src/{target}`"));
                    continue;
                }
                for (local, theirs, span) in import.names {
                    let items = &self.scopes[&target].items;
                    let exported: Vec<String> = items
                        .functions
                        .iter()
                        .filter(|(_, exported)| *exported)
                        .filter_map(|(f, _)| f.id.as_ref().map(|i| i.name.as_str().to_owned()))
                        .chain(items.consts.iter().filter(|(_, e)| *e).flat_map(|(d, _)| {
                            d.declarations.iter().filter_map(|one| match &one.id {
                                BindingPattern::BindingIdentifier(id) => {
                                    Some(id.name.as_str().to_owned())
                                }
                                _ => None,
                            })
                        }))
                        .chain(
                            items
                                .types
                                .iter()
                                .filter(|(_, (_, e))| *e)
                                .map(|(name, _)| name.clone()),
                        )
                        .collect();
                    if !exported.contains(&theirs) {
                        let hint = meant(&theirs, exported.iter().map(String::as_str));
                        self.err(span, format!("`src/{target}` exports no `{theirs}`{hint}"));
                        continue;
                    }
                    if self.declares(path, &local) {
                        self.err(span, format!("`{local}` is declared twice"));
                        continue;
                    }
                    let scope = self.scopes.get_mut(path).expect("listed");
                    scope.imported.insert(local, (target.clone(), theirs));
                }
            }
        }
    }

    /// Whether the file at `path` declares or imports `name`.
    fn declares(&self, path: &str, name: &str) -> bool {
        let scope = &self.scopes[path];
        scope.imported.contains_key(name)
            || scope.items.types.contains_key(name)
            || scope
                .items
                .functions
                .iter()
                .any(|(f, _)| f.id.as_ref().is_some_and(|i| i.name == name))
            || scope.items.consts.iter().any(|(d, _)| {
                d.declarations.iter().any(|one| {
                    matches!(&one.id, BindingPattern::BindingIdentifier(id) if id.name == name)
                })
            })
    }

    /// The file and name that `name`, written in the current file, stands for.
    fn home(&self, name: &str) -> (String, String) {
        self.scopes
            .get(&self.file)
            .and_then(|scope| scope.imported.get(name))
            .cloned()
            .unwrap_or_else(|| (self.file.clone(), name.to_owned()))
    }

    /// The value of the constant `name` of the file at `path`, working it out
    /// the first time.
    fn evaluate(&mut self, path: &str, name: &str, seen: &mut HashSet<(String, String)>) {
        deeper(|| self.evaluate_here(path, name, seen))
    }

    fn evaluate_here(&mut self, path: &str, name: &str, seen: &mut HashSet<(String, String)>) {
        if self
            .scopes
            .get(path)
            .is_none_or(|s| s.constants.contains_key(name))
        {
            return;
        }
        let found = self.scopes[path].items.consts.iter().find_map(|(d, _)| {
            let d: &'p oxc_ast::ast::VariableDeclaration<'p> = d;
            d.declarations.iter().find(
                |one| matches!(&one.id, BindingPattern::BindingIdentifier(id) if id.name == name),
            )
        });
        let Some(declarator) = found else {
            return;
        };
        let back = (self.file.clone(), self.text);
        let text = self.scopes[path].text;
        self.enter(path, text);
        if !seen.insert((path.to_owned(), name.to_owned())) {
            self.err(declarator.span, format!("`{name}` is defined by itself"));
        } else if let Some(init) = &declarator.init {
            let annotated = self.annotation(&declarator.type_annotation);
            // What it names first, so that they are known.
            for named in names_in(init) {
                let (from, theirs) = self.home(named);
                self.evaluate(&from, &theirs, seen);
            }
            if let Some((constant, ty)) = self.const_value(init, annotated.as_ref()) {
                match annotated {
                    Some(a) if a != ty => self.mismatch(init.span(), &a, &ty),
                    _ => {
                        let scope = self.scopes.get_mut(path).expect("listed");
                        scope.constants.insert(name.to_owned(), constant);
                    }
                }
            }
        }
        self.enter(&back.0, back.1);
    }

    fn constant_named(&self, name: &str) -> Option<Constant> {
        let (path, theirs) = self.home(name);
        self.scopes.get(&path)?.constants.get(&theirs).cloned()
    }

    fn function_named(&self, name: &str) -> Option<MethodSig> {
        let (path, theirs) = self.home(name);
        self.scopes.get(&path)?.functions.get(&theirs).cloned()
    }

    /// Declare every constant and function outside the class, so that the
    /// class and the functions can use them in any order.
    fn declare_items(&mut self) {
        self.link_imports();
        let paths: Vec<String> = self.scopes.keys().cloned().collect();
        for path in &paths {
            let names: Vec<String> = self.scopes[path]
                .items
                .consts
                .iter()
                .flat_map(|(d, _)| d.declarations.iter())
                .filter_map(|one| match &one.id {
                    BindingPattern::BindingIdentifier(id) => Some(id.name.as_str().to_owned()),
                    _ => None,
                })
                .collect();
            for name in names {
                self.evaluate(path, &name, &mut HashSet::new());
            }
        }
        for path in &paths {
            let text = self.scopes[path].text;
            self.enter(path, text);
            for (function, _) in self.scopes[path].items.functions.clone() {
                let Some(id) = &function.id else {
                    self.err(function.span, "a function needs a name");
                    continue;
                };
                let name = id.name.as_str().to_owned();
                if self.scopes[path].functions.contains_key(&name) {
                    self.err(id.span, format!("function `{name}` is declared twice"));
                    continue;
                }
                let Some((params, ret, is_async)) = self.method_sig(function) else {
                    continue;
                };
                let full = format!("{path}::{name}");
                let declared =
                    self.modb
                        .declare_function(&full, params.clone(), ret.clone(), false);
                if let Some(handle) = self.built(declared) {
                    let sig = MethodSig {
                        handle,
                        name: full,
                        params,
                        ret,
                        is_async,
                        remote: None,
                        span: id.span,
                    };
                    let scope = self.scopes.get_mut(path).expect("listed");
                    scope.functions.insert(name, sig);
                }
            }
        }
        self.enter("", self.src.source);
    }

    fn lower_functions(&mut self) {
        let paths: Vec<String> = self.scopes.keys().cloned().collect();
        for path in &paths {
            let text = self.scopes[path].text;
            self.enter(path, text);
            for (function, _) in self.scopes[path].items.functions.clone() {
                let Some(name) = function.id.as_ref().map(|i| i.name.as_str()) else {
                    continue;
                };
                if let Some(sig) = self.scopes[path].functions.get(name).cloned() {
                    self.lower_method(function, name, &sig);
                }
            }
        }
        self.enter("", self.src.source);
    }

    // ---- types ---------------------------------------------------------------

    fn resolve_type(&mut self, ty: &TSType<'_>) -> Option<Type> {
        deeper(|| self.resolve_type_here(ty))
    }

    fn resolve_type_here(&mut self, ty: &TSType<'_>) -> Option<Type> {
        let span = ty.span();
        match ty {
            TSType::TSNumberKeyword(_) => Some(Type::Float),
            TSType::TSBooleanKeyword(_) => Some(Type::Bool),
            TSType::TSStringKeyword(_) => Some(Type::Str),
            TSType::TSVoidKeyword(_) => Some(Type::Unit),
            TSType::TSParenthesizedType(p) => self.resolve_type(&p.type_annotation),
            TSType::TSTypeOperatorType(o) if o.operator == TSTypeOperatorOperator::Readonly => {
                self.resolve_type(&o.type_annotation)
            }
            TSType::TSArrayType(array) => Some(Type::list(self.resolve_type(&array.element_type)?)),
            TSType::TSTupleType(tuple) => {
                let mut items = Vec::new();
                for element in &tuple.element_types {
                    items.push(self.resolve_type(element.to_ts_type())?);
                }
                let tuple = Type::Tuple(items);
                if type_parts(&tuple) > MAX_PARTS {
                    self.err(span, "this type holds too many values");
                    return None;
                }
                Some(tuple)
            }
            TSType::TSTypeReference(reference) => {
                let TSTypeName::IdentifierReference(name) = &reference.type_name else {
                    self.err(span, "qualified type names are not supported");
                    return None;
                };
                let name = name.name.as_str();
                let args: Vec<_> = reference
                    .type_arguments
                    .iter()
                    .flat_map(|a| a.params.iter())
                    .collect();
                match name {
                    "int" => Some(Type::Int),
                    "float" => Some(Type::Float),
                    "Entity" => Some(Type::Entity),
                    "Array" | "ReadonlyArray" => {
                        let [element] = args[..] else {
                            self.err(span, "`Array` takes an element type: `Array<int>`");
                            return None;
                        };
                        Some(Type::list(self.resolve_type(element)?))
                    }
                    "Map" => {
                        let [key, value] = args[..] else {
                            self.err(
                                span,
                                "`Map` takes a key and a value type: `Map<string, int>`",
                            );
                            return None;
                        };
                        let key = self.resolve_type(key)?;
                        if !key.is_key() {
                            self.err(span, "a map key must be boolean, int or string");
                            return None;
                        }
                        Some(Type::map(key, self.resolve_type(value)?))
                    }
                    _ => match self.modb.engine_type(name) {
                        Some(ty) => Some(ty),
                        None => self.alias(name, span),
                    },
                }
            }
            _ => {
                self.err(span, "this type is not supported: use number, int, boolean, string, an array, a `Map`, a tuple, Entity, or a type the engine provides");
                None
            }
        }
    }

    /// The type a type alias of the current file, or one it imports, names.
    fn alias(&mut self, name: &str, span: Span) -> Option<Type> {
        let (path, theirs) = self.home(name);
        let known = self.scopes.get(&path).and_then(|scope| {
            scope
                .items
                .types
                .get(&theirs)
                .map(|(ty, _)| (*ty, scope.types.get(&theirs).cloned(), scope.text))
        });
        let Some((annotation, resolved, text)) = known else {
            let engine = Types::global();
            let names = engine
                .components()
                .map(|c| c.name)
                .chain(engine.value_types())
                .chain([
                    "int", "number", "boolean", "string", "Entity", "Map", "Array",
                ]);
            let hint = meant(name, names);
            self.err(span, format!("unknown type `{name}`{hint}"));
            return None;
        };
        match resolved {
            Some(Some(ty)) => Some(ty),
            Some(None) => {
                self.err(span, format!("the type `{name}` cannot be worked out: it contains itself, or has an error"));
                None
            }
            None => {
                let set = |cx: &mut Self, ty| {
                    let scope = cx.scopes.get_mut(&path).expect("found");
                    scope.types.insert(theirs.clone(), ty);
                };
                set(self, None);
                let back = (self.file.clone(), self.text);
                self.enter(&path, text);
                let ty = self.resolve_type(annotation);
                self.enter(&back.0, back.1);
                set(self, ty.clone());
                ty
            }
        }
    }

    fn annotation(
        &mut self,
        annotation: &Option<oxc_allocator::Box<'_, oxc_ast::ast::TSTypeAnnotation<'_>>>,
    ) -> Option<Type> {
        annotation
            .as_ref()
            .and_then(|a| self.resolve_type(&a.type_annotation))
    }

    // ---- natives -----------------------------------------------------------

    /// The native for `namespace.member`, accepting the sanitized spelling
    /// (`string_`, `new_`) the generated declarations use.
    fn native(
        &self,
        namespace: &str,
        member: &str,
    ) -> Option<std::sync::Arc<pulsar_script_vm::NativeFn>> {
        let candidates = |s: &str| {
            let mut v = vec![s.to_owned()];
            if let Some(stripped) = s.strip_suffix('_') {
                v.push(stripped.to_owned());
            }
            v
        };
        for ns in candidates(namespace) {
            for name in candidates(member) {
                if let Some(native) = self.modb.native(&format!("{ns}::{name}")) {
                    if callable(native) {
                        return Some(std::sync::Arc::clone(native));
                    }
                }
            }
        }
        None
    }

    // ---- compiling the class ---------------------------------------------------

    fn no_native(&mut self, span: Span, ns: &str, member: &str) {
        let wanted = format!("{ns}::{member}");
        let hint = if ns == "console" {
            " (did you mean `log.info`?)".to_owned()
        } else {
            let names: Vec<&str> = self
                .natives
                .functions()
                .filter(|n| callable(n))
                .map(|n| n.name.as_str())
                .collect();
            meant(&wanted, names).replace("::", ".")
        };
        self.err(span, format!("no native `{ns}.{member}`{hint}"));
    }

    fn compile(mut self, class: &Class<'_>) -> Compiled {
        self.declare_items();
        let class_name = self.src.class_name.to_owned();
        match &class.id {
            Some(id) if id.name.as_str() == class_name => {}
            Some(id) => self.err(
                id.span,
                format!(
                    "the class is named `{}` but its directory is `{class_name}`: they must match",
                    id.name
                ),
            ),
            None => self.err(
                class.span,
                format!("the class needs a name: `{class_name}`"),
            ),
        }
        if !class.decorators.is_empty() {
            self.unsupported(class.span, "class decorators");
        }
        if let Some(ClassHeritage { .. }) = &class.heritage {
            // `extends ScriptClass` is accepted (it gives editors `entity` and `time`).
            let ok = matches!(&class.heritage, Some(h) if matches!(&h.expression, Expression::Identifier(i) if i.name.as_str() == "ScriptClass"));
            if !ok {
                self.err(class.span, "a script class may only extend `ScriptClass`");
            }
        }
        if class.type_parameters.is_some() || !class.implements.is_empty() {
            self.unsupported(class.span, "generics and `implements`");
        }

        // Fields.
        let mut declared = Vec::new();
        let mut variables: Vec<Field> = Vec::new();
        let mut own = Vec::new();
        for element in &class.body.body {
            if let ClassElement::PropertyDefinition(property) = element {
                if property
                    .decorators
                    .iter()
                    .any(|d| is_own_component(&d.expression))
                {
                    own.extend(self.own_component_field(property));
                    continue;
                }
                if let Some(field) = self.field(property) {
                    let name = &field.name;
                    if variables.iter().any(|known| known.name == *name) {
                        self.err(property.span, format!("field `{name}` is declared twice"));
                        continue;
                    }
                    self.fields.push(name.clone());
                    declared.push(DeclaredField {
                        name: name.clone(),
                        ty: field.ty.to_string(),
                        renamed_from: field.renamed_from.clone(),
                    });
                    variables.push(field);
                }
            }
        }
        let schema = match ClassSchema::reconcile(self.src.schema, &declared) {
            Ok(schema) => Some(schema),
            Err(problems) => {
                for message in problems {
                    self.diagnostics.push(Diagnostic::error(message, 0, 0));
                }
                None
            }
        };
        // The fields are the module's variables; a field keeps the id its schema gave it.
        let mut watched = Vec::new();
        for field in variables {
            let id = schema
                .as_ref()
                .and_then(|schema| schema.id_of(&field.name))
                .map(str::to_owned);
            let added = self
                .modb
                .add_variable(field.name, field.ty, field.default, id);
            let Some(variable) = self.built(added) else {
                continue;
            };
            if let Some(to) = field.replicate {
                self.modb.replicate_variable(variable, to);
            }
            if field.dont_save {
                self.modb.leave_out_of_saves(variable);
            }
            if let Some((method, span)) = field.on_change {
                watched.push((variable, method, span));
            }
        }

        for (name, component, span) in own {
            self.add_own_component(name, component, span);
        }

        // Method signatures first, so calls can refer to methods declared later.
        let mut methods: Vec<(&Function<'_>, String)> = Vec::new();
        for element in &class.body.body {
            match element {
                ClassElement::MethodDefinition(method) => {
                    if method.kind != MethodDefinitionKind::Method {
                        let what = match method.kind {
                            MethodDefinitionKind::Constructor => {
                                "a constructor: initialise fields where they are declared"
                            }
                            _ => "accessors",
                        };
                        self.unsupported(method.span, what);
                        continue;
                    }
                    if method.r#static || method.key.is_computed() {
                        self.unsupported(method.span, "static or computed methods");
                        continue;
                    }
                    let PropertyKey::StaticIdentifier(key) = &method.key else {
                        self.unsupported(method.span, "this method name");
                        continue;
                    };
                    let name = key.name.as_str().to_owned();
                    let exported = !name.starts_with('_')
                        && !matches!(
                            method.accessibility,
                            Some(TSAccessibility::Private | TSAccessibility::Protected)
                        );
                    if self.methods.contains_key(&name) {
                        self.err(method.span, format!("method `{name}` is declared twice"));
                        continue;
                    }
                    if let Some((params, ret, is_async)) = self.method_sig(&method.value) {
                        let declared = self.modb.declare_function(
                            &name,
                            params.clone(),
                            ret.clone(),
                            exported,
                        );
                        if let Some(handle) = self.built(declared) {
                            let remote = self.remote(&name, &method.decorators, &params, &ret);
                            let sig = MethodSig {
                                handle,
                                name: name.clone(),
                                span: method.key.span(),
                                params,
                                ret,
                                is_async,
                                remote,
                            };
                            self.subscriptions(method, &sig);
                            self.methods.insert(name.clone(), sig);
                            methods.push((&method.value, name));
                        }
                    }
                }
                ClassElement::PropertyDefinition(_) => {}
                other => self.unsupported(
                    other.span(),
                    "static blocks, accessors and index signatures",
                ),
            }
        }
        self.check_lifecycle();
        for (variable, method, span) in watched {
            match self.methods.get(&method) {
                Some(sig) if sig.remote.is_some() => self.err(
                    span,
                    format!("`{method}` runs on a change, wherever the change is known: it may not have `@runsOn`"),
                ),
                Some(sig) if sig.params.is_empty() && sig.ret == Type::Unit && !sig.is_async => {
                    self.modb.watch_variable(variable, sig.handle);
                }
                Some(_) => self.err(
                    span,
                    format!("`{method}` runs on a change: it may take and return nothing, and not be `async`"),
                ),
                None => self.err(span, format!("the class has no method `{method}`")),
            }
        }

        // Lower the functions outside the class, then each method.
        self.lower_functions();
        for (function, name) in &methods {
            let sig = self.methods[name].clone();
            self.lower_method(function, name, &sig);
        }

        if self.diagnostics.iter().any(Diagnostic::is_error) {
            return Compiled {
                module: None,
                diagnostics: self.diagnostics,
                schema,
                imports: Vec::new(),
            };
        }
        let schema = schema.expect("reconciled when there are no errors");
        self.modb.set_class_version(schema.version);
        let module: Result<Module, BuildError> = self.modb.finish();
        match module {
            Ok(module) => Compiled {
                module: Some(module),
                diagnostics: self.diagnostics,
                schema: Some(schema),
                imports: Vec::new(),
            },
            Err(error) => {
                self.diagnostics
                    .push(Diagnostic::error(format!("internal error: {error}"), 0, 0));
                Compiled {
                    module: None,
                    diagnostics: self.diagnostics,
                    schema: Some(schema),
                    imports: Vec::new(),
                }
            }
        }
    }

    /// An `@ownComponent` field's name and component class.
    fn own_component_field(
        &mut self,
        property: &oxc_ast::ast::PropertyDefinition<'_>,
    ) -> Option<(String, String, Span)> {
        let PropertyKey::StaticIdentifier(key) = &property.key else {
            self.unsupported(property.span, "this field name");
            return None;
        };
        if property.r#static
            || property.key.is_computed()
            || property.declare
            || property.value.is_some()
            || property.decorators.len() != 1
        {
            self.err(
                property.span,
                "an `@ownComponent` field has no initializer, modifier or other decorator",
            );
            return None;
        }
        if property.type_annotation.is_none() {
            self.err(
                property.span,
                "an `@ownComponent` field needs a component type",
            );
            return None;
        }
        match self.annotation(&property.type_annotation)? {
            Type::Component(component) => {
                Some((key.name.as_str().to_owned(), component, property.span))
            }
            _ => {
                self.err(
                    property.span,
                    "an `@ownComponent` field needs a component type",
                );
                None
            }
        }
    }

    /// Make `this.<name>` read the variable the engine binds to this object's
    /// component of class `component`. It is not part of the class's schema:
    /// it holds nothing to keep.
    fn add_own_component(&mut self, name: String, component: String, span: Span) {
        if self.modb.variable(&name).is_some() || self.own_components.contains_key(&name) {
            self.err(span, format!("field `{name}` is declared twice"));
            return;
        }
        let variable = format!("{OWN_COMPONENT_PREFIX}{component}");
        let ty = Type::Component(component);
        let index = match self.modb.variable(&variable) {
            Some((index, _)) => index,
            None => {
                let added = self.modb.add_variable(variable, ty.clone(), None, None);
                let Some(index) = self.built(added) else {
                    return;
                };
                index
            }
        };
        self.own_components.insert(name, (index, ty));
    }

    /// The variable `this.<name>` reads.
    fn this_field(&self, name: &str) -> Option<(u32, Type)> {
        self.own_components.get(name).cloned().or_else(|| {
            self.modb
                .variable(name)
                .map(|(index, ty)| (index, ty.clone()))
        })
    }

    /// The subscriptions a method's `@on` and `@onComponent` decorators ask
    /// for. The linker checks the parameters against the event's fields.
    fn subscriptions(&mut self, method: &oxc_ast::ast::MethodDefinition<'_>, sig: &MethodSig) {
        for decorator in &method.decorators {
            if is_remote(decorator) {
                continue;
            }
            let subscription =
                string_call(&decorator.expression).and_then(|(callee, args)| {
                    match (callee, &args[..]) {
                        ("on", [event, scope]) => {
                            let scope = match *scope {
                                "self" => SubscriptionScope::Self_,
                                "global" => SubscriptionScope::Global,
                                "class" => SubscriptionScope::Class,
                                _ => return None,
                            };
                            Some((*event, Ok(scope)))
                        }
                        ("onComponent", [field, event]) => Some((*event, Err(*field))),
                        _ => None,
                    }
                });
            let Some((event, scope)) = subscription else {
                self.err(
                    decorator.span,
                    "a method may only be decorated with `@on(\"event\", \"self\" | \"global\" | \"class\")`, `@onComponent(\"field\", \"event\")`, `@runsOn(\"server\" | \"owner\" | \"everyone\")` and `@unreliable()`",
                );
                continue;
            };
            let scope = match scope {
                Ok(scope) => scope,
                Err(field) => match self.own_components.get(field) {
                    Some((variable, _)) => SubscriptionScope::Component(*variable),
                    None => {
                        self.err(
                            decorator.span,
                            format!("the class has no `@ownComponent` field `{field}`"),
                        );
                        continue;
                    }
                },
            };
            if sig.ret != Type::Unit {
                self.err(decorator.span, "an event handler returns `void`");
                continue;
            }
            self.modb
                .subscribe(EventRef::Name(event.to_owned()), sig.handle, scope);
        }
    }

    /// `begin_play()`, `tick(dt: number)`, `end_play()`, `on_return(awaySeconds: number)` and
    /// `migrate(from: int)` have fixed signatures.
    fn check_lifecycle(&mut self) {
        let expect = [
            ("begin_play", vec![], "begin_play(): void"),
            ("end_play", vec![], "end_play(): void"),
            ("tick", vec![Type::Float], "tick(delta: number): void"),
            (
                "on_return",
                vec![Type::Float],
                "on_return(awaySeconds: number): void",
            ),
            (
                "migrate",
                vec![Type::Int],
                "migrate(fromVersion: int): void",
            ),
        ];
        for (name, params, text) in expect {
            if let Some(sig) = self.methods.get(name).cloned() {
                if sig.params != params
                    || sig.ret != Type::Unit
                    || sig.is_async && name == "migrate"
                {
                    self.err(sig.span, format!("`{name}` must be declared `{text}`"));
                }
            }
        }
    }

    fn field(&mut self, property: &oxc_ast::ast::PropertyDefinition<'_>) -> Option<Field> {
        if property.r#static || property.key.is_computed() || property.declare {
            self.unsupported(property.span, "static, computed or `declare` fields");
            return None;
        }
        let PropertyKey::StaticIdentifier(key) = &property.key else {
            self.unsupported(property.span, "this field name");
            return None;
        };
        let name = key.name.as_str().to_owned();
        let (mut renamed_from, mut replicate, mut on_change) = (None, None, None);
        let mut dont_save = false;
        for decorator in &property.decorators {
            // The one decorator that is written without a call.
            if matches!(&decorator.expression, Expression::Identifier(id) if id.name == "dontSave")
            {
                dont_save = true;
                continue;
            }
            match decorator_call(&decorator.expression) {
                Some(("dontSave", None)) => dont_save = true,
                Some(("renamedFrom", Some(old))) => renamed_from = Some(old),
                Some(("replicated", None)) => replicate = Some(ReplicateTo::Everyone),
                Some(("replicated", Some(to))) if to == "everyone" => {
                    replicate = Some(ReplicateTo::Everyone);
                }
                Some(("replicated", Some(to))) if to == "owner" => {
                    replicate = Some(ReplicateTo::Owner);
                }
                Some(("onChange", Some(method))) => on_change = Some((method, decorator.span)),
                _ => self.err(
                    decorator.span,
                    "a field may have the decorators `@renamedFrom(\"oldName\")`, `@replicated()`, \
                     `@replicated(\"owner\")`, `@dontSave` and `@onChange(\"method\")`",
                ),
            }
        }
        let annotated = self.annotation(&property.type_annotation);
        if property.type_annotation.is_some() && annotated.is_none() {
            return None;
        }
        let (default, inferred) = match &property.value {
            Some(value) => {
                let (constant, ty) = self.const_value(value, annotated.as_ref())?;
                // An empty array or map is what a field starts as anyway.
                let empty = matches!(&constant, Constant::List { items, .. } if items.is_empty())
                    || matches!(&constant, Constant::Map { entries, .. } if entries.is_empty());
                ((!empty).then_some(constant), Some(ty))
            }
            None => (None, None),
        };
        let ty = match (annotated, inferred) {
            (Some(a), Some(i)) if a != i => {
                self.err(
                    property.span,
                    format!(
                        "field `{name}` is `{}` but its initializer is `{}`",
                        crate::declarations::ts_type(&a),
                        crate::declarations::ts_type(&i)
                    ),
                );
                return None;
            }
            (Some(a), _) => a,
            (None, Some(i)) => i,
            (None, None) => {
                self.err(
                    property.span,
                    format!("field `{name}` needs a type annotation or an initializer"),
                );
                return None;
            }
        };
        if replicate.is_some() && !ty.can_travel() {
            let ty = crate::declarations::ts_type(&ty);
            let message = format!("field `{name}` cannot be replicated: a `{ty}` cannot be sent");
            self.err(property.span, message);
            return None;
        }
        Some(Field {
            name,
            ty,
            default,
            renamed_from,
            replicate,
            dont_save,
            on_change,
        })
    }

    /// Where calls of the method `name` run, from its decorators
    /// (`MethodSig::remote`).
    fn remote(
        &mut self,
        name: &str,
        decorators: &[Decorator<'_>],
        params: &[Type],
        ret: &Type,
    ) -> Option<(RunsOn, bool)> {
        let decorators = decorators.iter().filter(|decorator| is_remote(decorator));
        let last = decorators.clone().next_back()?.span;
        let (mut runs_on, mut reliable) = (None, true);
        for decorator in decorators {
            let call = decorator_call(&decorator.expression);
            match call.as_ref().map(|(name, to)| (*name, to.as_deref())) {
                Some(("runsOn", Some("server"))) => runs_on = Some(RunsOn::Server),
                Some(("runsOn", Some("owner"))) => runs_on = Some(RunsOn::Owner),
                Some(("runsOn", Some("everyone"))) => runs_on = Some(RunsOn::Everyone),
                Some(("unreliable", None)) => reliable = false,
                _ => {
                    self.err(
                        decorator.span,
                        "where a method runs is `@runsOn(\"server\")`, `@runsOn(\"owner\")` or \
                         `@runsOn(\"everyone\")` and, with one of them, `@unreliable()`",
                    );
                    return None;
                }
            }
        }
        let Some(runs_on) = runs_on else {
            self.err(last, "`@unreliable()` is for a method with `@runsOn`");
            return None;
        };
        let engine_calls = ["begin_play", "end_play", "tick", "on_return", "migrate"];
        let problem = if engine_calls.contains(&name) {
            Some("the engine runs it on every machine".to_owned())
        } else if *ret != Type::Unit {
            Some("its caller would never get what it returns".to_owned())
        } else {
            params.iter().find(|ty| !ty.can_travel()).map(|ty| {
                let ty = crate::declarations::ts_type(ty);
                format!("a `{ty}` cannot be sent")
            })
        };
        if let Some(problem) = problem {
            self.err(
                last,
                format!("`{name}` cannot run on another machine: {problem}"),
            );
            return None;
        }
        Some((runs_on, reliable))
    }

    /// A method's parameter types, return type and whether it is async.
    fn method_sig(&mut self, function: &Function<'_>) -> Option<(Vec<Type>, Type, bool)> {
        if function.generator || function.type_parameters.is_some() || function.this_param.is_some()
        {
            self.unsupported(function.span, "generators, generics and `this` parameters");
            return None;
        }
        if function.params.rest.is_some() {
            self.unsupported(function.span, "rest parameters");
            return None;
        }
        let mut params = Vec::new();
        let mut ok = true;
        for parameter in &function.params.items {
            match self.param(parameter) {
                Some((_, ty)) => params.push(ty),
                None => ok = false,
            }
        }
        let ret = match &function.return_type {
            None => Type::Unit,
            Some(annotation) => match &annotation.type_annotation {
                TSType::TSTypeReference(r)
                    if function.r#async
                        && matches!(&r.type_name, TSTypeName::IdentifierReference(i) if i.name.as_str() == "Promise") =>
                {
                    let inner = r.type_arguments.as_ref().and_then(|a| a.params.first());
                    match inner {
                        Some(TSType::TSVoidKeyword(_)) | None => Type::Unit,
                        _ => {
                            self.err(annotation.span, "an async method returns `Promise<void>`");
                            ok = false;
                            Type::Unit
                        }
                    }
                }
                other => match self.resolve_type(other) {
                    Some(t) => t,
                    None => {
                        ok = false;
                        Type::Unit
                    }
                },
            },
        };
        if function.r#async && ret != Type::Unit {
            self.err(function.span, "an async method returns `Promise<void>`");
            ok = false;
        }
        ok.then_some((params, ret, function.r#async))
    }

    fn param(&mut self, parameter: &FormalParameter<'_>) -> Option<(String, Type)> {
        let BindingPattern::BindingIdentifier(id) = &parameter.pattern else {
            self.unsupported(parameter.span, "destructured parameters");
            return None;
        };
        if parameter.initializer.is_some() || parameter.optional {
            self.unsupported(parameter.span, "default and optional parameters");
            return None;
        }
        let Some(annotation) = &parameter.type_annotation else {
            self.err(
                parameter.span,
                format!("parameter `{}` needs a type annotation", id.name),
            );
            return None;
        };
        let ty = self.resolve_type(&annotation.type_annotation)?;
        if ty == Type::Unit {
            self.err(parameter.span, "a parameter cannot be `void`");
            return None;
        }
        Some((id.name.as_str().to_owned(), ty))
    }

    // ---- constant expressions -----------------------------------------------------

    /// A field initializer: a literal, or `T.new_(numbers..)` of a value type.
    fn const_value(
        &mut self,
        expr: &Expression<'_>,
        expected: Option<&Type>,
    ) -> Option<(Constant, Type)> {
        let (constant, ty) = self.const_value_unbounded(expr, expected)?;
        if constant_parts(&constant) > MAX_PARTS {
            self.err(expr.span(), "this constant holds too many values");
            return None;
        }
        Some((constant, ty))
    }

    fn const_value_unbounded(
        &mut self,
        expr: &Expression<'_>,
        expected: Option<&Type>,
    ) -> Option<(Constant, Type)> {
        match expr {
            Expression::ParenthesizedExpression(p) => self.const_value(&p.expression, expected),
            Expression::BooleanLiteral(b) => Some((Constant::Bool(b.value), Type::Bool)),
            Expression::StringLiteral(s) => {
                Some((Constant::Str(s.value.display().to_string()), Type::Str))
            }
            Expression::NumericLiteral(n) => Some(number_constant(
                n.value,
                n.raw.as_ref().map(|r| r.as_str()),
                expected,
            )),
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::UnaryNegation => {
                if let Expression::NumericLiteral(n) = &u.argument {
                    let (constant, ty) =
                        number_constant(-n.value, n.raw.as_ref().map(|r| r.as_str()), expected);
                    return Some((constant, ty));
                }
                self.err(expr.span(), "a field initializer must be a literal");
                None
            }
            Expression::Identifier(id) if self.constant_named(id.name.as_str()).is_some() => {
                let constant = self.constant_named(id.name.as_str())?;
                let ty = constant.ty();
                Some((constant, ty))
            }
            Expression::ArrayExpression(array) => self.const_array(array, expected),
            Expression::NewExpression(new) => self.const_map(new, expected),
            Expression::CallExpression(call) => {
                let Expression::StaticMemberExpression(member) = &call.callee else {
                    self.err(expr.span(), "a field initializer must be a literal");
                    return None;
                };
                let Expression::Identifier(ty) = &member.object else {
                    self.err(expr.span(), "a field initializer must be a literal");
                    return None;
                };
                let name = ty.name.as_str();
                let is_value_type = TypeRegistry::global().value_types().any(|v| v == name);
                if !is_value_type || member.property.name.as_str().trim_end_matches('_') != "new" {
                    self.err(expr.span(), "a field initializer must be a literal or `Type.new_(numbers..)` of a value type");
                    return None;
                }
                let mut parts = Vec::new();
                for argument in &call.arguments {
                    match argument.as_expression().and_then(numeric_literal) {
                        Some(value) => parts.push(value),
                        None => {
                            self.err(
                                argument.span(),
                                "value-type initializers take number literals",
                            );
                            return None;
                        }
                    }
                }
                let json = format!(
                    "[{}]",
                    parts
                        .iter()
                        .map(f64::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                );
                if let Err(message) = TypeRegistry::global().decode_value(name, &json) {
                    self.err(expr.span(), format!("not a valid `{name}`: {message}"));
                    return None;
                }
                Some((
                    Constant::Value {
                        ty: name.to_owned(),
                        json,
                    },
                    Type::Object(name.to_owned()),
                ))
            }
            _ => {
                self.err(expr.span(), "a field initializer must be a literal");
                None
            }
        }
    }

    fn const_item(
        &mut self,
        expr: &Expression<'_>,
        expected: &mut Option<Type>,
    ) -> Option<Constant> {
        let (constant, ty) = self.const_value(expr, expected.as_ref())?;
        match expected {
            Some(expected) if *expected != ty => {
                self.mismatch(expr.span(), expected, &ty);
                None
            }
            Some(_) => Some(constant),
            None => {
                *expected = Some(ty);
                Some(constant)
            }
        }
    }

    fn const_array(
        &mut self,
        array: &ArrayExpression<'_>,
        expected: Option<&Type>,
    ) -> Option<(Constant, Type)> {
        let mut items = Vec::new();
        for element in &array.elements {
            let Some(item) = element.as_expression() else {
                self.err(element.span(), "a constant array lists its elements");
                return None;
            };
            items.push(item);
        }
        if let Some(Type::Tuple(types)) = expected {
            if types.len() == items.len() {
                let mut parts = Vec::new();
                for (item, ty) in items.iter().zip(types) {
                    parts.push(self.const_item(item, &mut Some(ty.clone()))?);
                }
                return Some((Constant::Tuple(parts), Type::Tuple(types.clone())));
            }
        }
        let mut element = match expected {
            Some(Type::List(element)) => Some((**element).clone()),
            _ => collections::fraction_among(&items).then_some(Type::Float),
        };
        let mut parts = Vec::new();
        for item in items {
            parts.push(self.const_item(item, &mut element)?);
        }
        let Some(element) = element else {
            self.err(array.span, "an empty array needs a type: `int[] = []`");
            return None;
        };
        let ty = Type::list(element.clone());
        Some((
            Constant::List {
                element,
                items: parts,
            },
            ty,
        ))
    }

    fn const_map(
        &mut self,
        new: &NewExpression<'_>,
        expected: Option<&Type>,
    ) -> Option<(Constant, Type)> {
        let fail = "a constant map is `new Map<K, V>()` or `new Map([[key, value], ..])`";
        if !matches!(&new.callee, Expression::Identifier(i) if i.name == "Map") {
            self.err(new.span, "a field initializer must be a literal");
            return None;
        }
        let (mut key, mut value) = match (&new.type_arguments, expected) {
            (Some(arguments), _) => {
                let names: Vec<_> = arguments.params.iter().collect();
                let [key, value] = names[..] else {
                    self.err(new.span, "`Map` takes a key and a value type");
                    return None;
                };
                (
                    Some(self.resolve_type(key)?),
                    Some(self.resolve_type(value)?),
                )
            }
            (None, Some(Type::Map(key, value))) => (Some((**key).clone()), Some((**value).clone())),
            (None, _) => (None, None),
        };
        let mut entries = Vec::new();
        match new.arguments.as_slice() {
            [] => {}
            [Argument::ArrayExpression(array)] => {
                for element in &array.elements {
                    let pair = match element {
                        ArrayExpressionElement::ArrayExpression(pair)
                            if pair.elements.len() == 2 =>
                        {
                            pair.elements[0]
                                .as_expression()
                                .zip(pair.elements[1].as_expression())
                        }
                        _ => None,
                    };
                    let Some((k, v)) = pair else {
                        self.err(element.span(), fail);
                        return None;
                    };
                    let k = self.const_item(k, &mut key)?;
                    entries.push((k, self.const_item(v, &mut value)?));
                }
            }
            _ => {
                self.err(new.span, fail);
                return None;
            }
        }
        let (Some(key), Some(value)) = (key, value) else {
            self.err(
                new.span,
                "an empty map needs types: `new Map<string, int>()`",
            );
            return None;
        };
        if !key.is_key() {
            self.err(new.span, "a map key must be boolean, int or string");
            return None;
        }
        let ty = Type::map(key.clone(), value.clone());
        Some((
            Constant::Map {
                key,
                value,
                entries,
            },
            ty,
        ))
    }

    // ---- methods ---------------------------------------------------------------------

    fn lower_method(&mut self, function: &Function<'_>, name: &str, sig: &MethodSig) {
        let Some(body) = &function.body else {
            self.err(function.span, format!("method `{name}` has no body"));
            return;
        };
        let mut f = Fx {
            b: self.modb.begin_function(sig.handle),
            is_async: sig.is_async,
            outside: sig.name.contains("::"),
            shared: HashMap::new(),
            names: HashSet::new(),
        };
        if let Some((runs_on, reliable)) = sig.remote {
            let opened = (self.modb).open_remote(&mut f.b, sig.handle, runs_on, reliable);
            if self.built(opened).is_none() {
                return;
            }
        }
        for (index, (parameter, ty)) in function.params.items.iter().zip(&sig.params).enumerate() {
            let BindingPattern::BindingIdentifier(id) = &parameter.pattern else {
                continue;
            };
            let reg = f.b.param_reg(index);
            if is_collection(ty) {
                f.shared.insert(reg, "this one is a parameter");
            }
            f.names.insert(id.name.as_str().to_owned());
            f.b.bind_local(id.name.as_str().to_owned(), reg, ty.clone(), true);
        }
        for statement in &body.statements {
            self.statement(&mut f, statement);
        }
        // Every jump target must be an instruction, including the one past a
        // trailing `if` or loop, so a method always ends with one.
        let terminated = body.statements.iter().any(terminates);
        if sig.ret == Type::Unit {
            self.emit(&mut f, Instr::Return { value: None });
        } else if !terminated {
            self.err(
                function.span,
                format!("not all code paths of `{name}` return a value"),
            );
        } else {
            // Every path returns, so this is never reached.
            f.b.unreachable();
        }
        // A method that already has errors is half lowered: its labels and
        // jumps are not worth a second complaint.
        if let Err(error) = self.modb.finish_function(sig.handle, f.b) {
            if !self.diagnostics.iter().any(Diagnostic::is_error) {
                self.builder_error(error);
            }
        }
    }

    fn new_reg(&mut self, f: &mut Fx, ty: Type) -> Reg {
        match f.b.new_reg(ty) {
            Ok(reg) => reg,
            Err(error) => {
                self.builder_error(error);
                0
            }
        }
    }

    fn at(&mut self, f: &mut Fx, span: Span) {
        let (line, column) = self.lines.position(self.text, span.start);
        let file = if self.file.is_empty() {
            self.src.file
        } else {
            &self.file
        };
        f.b.set_loc(SourceLoc::at(file, line, column));
    }

    fn emit(&mut self, f: &mut Fx, instr: Instr) -> usize {
        f.b.emit(instr)
    }

    fn load_var(&mut self, f: &mut Fx, var: u32) -> Reg {
        let loaded = self.modb.load_var(&mut f.b, var);
        self.built(loaded).unwrap_or(0)
    }

    fn store_var(&mut self, f: &mut Fx, var: u32, src: Reg) {
        let stored = self.modb.store_var(&mut f.b, var, src);
        self.built(stored);
    }

    // ---- statements ----------------------------------------------------------------------

    fn statement(&mut self, f: &mut Fx, statement: &Statement<'_>) {
        deeper(|| self.statement_here(f, statement))
    }

    fn statement_here(&mut self, f: &mut Fx, statement: &Statement<'_>) {
        self.at(f, statement.span());
        match statement {
            Statement::EmptyStatement(_) => {}
            Statement::BlockStatement(block) => {
                f.b.push_scope();
                for s in &block.body {
                    self.statement(f, s);
                }
                f.b.pop_scope();
            }
            Statement::ExpressionStatement(e) => {
                self.expression(f, &e.expression, None, true);
            }
            Statement::VariableDeclaration(declaration) => self.declaration(f, declaration),
            Statement::IfStatement(s) => {
                let Some(cond) = self.boolean(f, &s.test) else {
                    return;
                };
                let (then, otherwise) = (f.b.new_label(), f.b.new_label());
                f.b.branch(cond, then, otherwise);
                f.b.bind(then);
                self.scoped(f, &s.consequent);
                match &s.alternate {
                    Some(alternate) => {
                        let end = f.b.new_label();
                        f.b.jump(end);
                        f.b.bind(otherwise);
                        self.scoped(f, alternate);
                        f.b.bind(end);
                    }
                    None => {
                        f.b.bind(otherwise);
                    }
                }
            }
            Statement::WhileStatement(s) => {
                let top = f.b.label_here();
                let Some(cond) = self.boolean(f, &s.test) else {
                    return;
                };
                let (body, end) = (f.b.new_label(), f.b.new_label());
                f.b.branch(cond, body, end);
                f.b.bind(body);
                f.b.enter_loop(end, top);
                self.scoped(f, &s.body);
                f.b.exit_loop();
                f.b.jump(top);
                f.b.bind(end);
            }
            Statement::ForStatement(s) => {
                f.b.push_scope();
                match &s.init {
                    Some(ForStatementInit::VariableDeclaration(d)) => self.declaration(f, d),
                    Some(init) => {
                        if let Some(e) = init.as_expression() {
                            self.expression(f, e, None, true);
                        }
                    }
                    None => {}
                }
                let top = f.b.label_here();
                let (end, update) = (f.b.new_label(), f.b.new_label());
                if let Some(test) = &s.test {
                    let Some(cond) = self.boolean(f, test) else {
                        f.b.pop_scope();
                        return;
                    };
                    let body = f.b.new_label();
                    f.b.branch(cond, body, end);
                    f.b.bind(body);
                }
                f.b.enter_loop(end, update);
                self.scoped(f, &s.body);
                f.b.exit_loop();
                f.b.bind(update);
                if let Some(update_expr) = &s.update {
                    self.at(f, update_expr.span());
                    self.expression(f, update_expr, None, true);
                }
                f.b.jump(top);
                f.b.bind(end);
                f.b.pop_scope();
            }
            Statement::BreakStatement(s) => {
                if s.label.is_some() {
                    self.unsupported(s.span, "labels");
                    return;
                }
                if f.b.break_jump().is_err() {
                    self.err(s.span, "`break` outside a loop");
                }
            }
            Statement::ContinueStatement(s) => {
                if s.label.is_some() {
                    self.unsupported(s.span, "labels");
                    return;
                }
                if f.b.continue_jump().is_err() {
                    self.err(s.span, "`continue` outside a loop");
                }
            }
            Statement::ReturnStatement(s) => match (&s.argument, f.b.return_type().clone()) {
                (None, Type::Unit) => {
                    self.emit(f, Instr::Return { value: None });
                }
                (None, ret) => self.err(
                    s.span,
                    format!(
                        "this method returns `{}`",
                        crate::declarations::ts_type(&ret)
                    ),
                ),
                (Some(argument), Type::Unit) => {
                    self.err(argument.span(), "this method returns `void`")
                }
                (Some(argument), ret) => {
                    if let Some((reg, ty)) = self.expression(f, argument, Some(&ret), false) {
                        if ty == ret {
                            self.emit(f, Instr::Return { value: Some(reg) });
                        } else {
                            self.mismatch(argument.span(), &ret, &ty);
                        }
                    }
                }
            },
            Statement::DoWhileStatement(s) => self.unsupported(s.span, "`do ... while`"),
            Statement::ForInStatement(s) => self.unsupported(s.span, "`for ... in`"),
            Statement::ForOfStatement(s) => self.for_of(f, s),
            Statement::SwitchStatement(s) => self.err(s.span, "`switch` is not supported in script classes: use `if` and `else if`"),
            Statement::TryStatement(s) => self.err(s.span, "`try` is not supported in script classes: check before doing what could fail, such as with `map.has(key)`"),
            Statement::ThrowStatement(s) => self.err(s.span, "`throw` is not supported in script classes: report with `log.error(..)` and `return`"),
            Statement::LabeledStatement(s) => self.unsupported(s.span, "labels"),
            other => self.unsupported(other.span(), "this statement"),
        }
    }

    fn scoped(&mut self, f: &mut Fx, statement: &Statement<'_>) {
        f.b.push_scope();
        self.statement(f, statement);
        f.b.pop_scope();
    }

    fn declaration(&mut self, f: &mut Fx, declaration: &oxc_ast::ast::VariableDeclaration<'_>) {
        if declaration.kind == VariableDeclarationKind::Var {
            self.err(
                declaration.span,
                "use `let` or `const`: `var` is hoisted function-wide",
            );
            return;
        }
        for declarator in &declaration.declarations {
            let BindingPattern::BindingIdentifier(id) = &declarator.id else {
                self.unsupported(declarator.span, "destructuring");
                continue;
            };
            let annotated = self.annotation(&declarator.type_annotation);
            if declarator.type_annotation.is_some() && annotated.is_none() {
                continue;
            }
            let name = id.name.as_str().to_owned();
            if f.b.declared_in_scope(&name) {
                self.err(
                    id.span,
                    format!("`{name}` is already declared in this scope"),
                );
                continue;
            }
            let (reg, ty) = match (&declarator.init, annotated) {
                (Some(init), annotated) => {
                    let Some((value, ty)) = self.expression(f, init, annotated.as_ref(), false)
                    else {
                        continue;
                    };
                    if let Some(a) = &annotated {
                        if *a != ty {
                            self.mismatch(init.span(), a, &ty);
                            continue;
                        }
                    }
                    if ty == Type::Unit {
                        self.err(init.span(), "a `void` value cannot be stored");
                        continue;
                    }
                    // A fresh register: the variable must not alias a value it was copied from.
                    let reg = self.new_reg(f, ty.clone());
                    self.emit(
                        f,
                        Instr::Move {
                            dst: reg,
                            src: value,
                        },
                    );
                    (reg, ty)
                }
                (None, Some(ty)) => (self.new_reg(f, ty.clone()), ty),
                (None, None) => {
                    self.err(
                        declarator.span,
                        format!("`{name}` needs a type annotation or an initializer"),
                    );
                    continue;
                }
            };
            if let Some(init) = &declarator.init {
                self.stored_from(f, init);
                if is_collection(&ty) && self.is_copy(init) {
                    f.shared
                        .insert(reg, "this one was copied from another variable or field");
                }
            }
            f.names.insert(name.clone());
            f.b.bind_local(
                name,
                reg,
                ty,
                declaration.kind != VariableDeclarationKind::Const,
            );
        }
    }

    fn mismatch(&mut self, span: Span, expected: &Type, found: &Type) {
        self.err(
            span,
            format!(
                "expected `{}`, found `{}`{}",
                crate::declarations::ts_type(expected),
                crate::declarations::ts_type(found),
                if matches!(
                    (expected, found),
                    (Type::Int, Type::Float) | (Type::Float, Type::Int)
                ) {
                    " (convert with `x as int` or `x as number`)"
                } else {
                    ""
                }
            ),
        );
    }

    fn boolean(&mut self, f: &mut Fx, expr: &Expression<'_>) -> Option<Reg> {
        let (reg, ty) = self.expression(f, expr, Some(&Type::Bool), false)?;
        if ty == Type::Bool {
            Some(reg)
        } else {
            self.mismatch(expr.span(), &Type::Bool, &ty);
            None
        }
    }

    // ---- expressions ----------------------------------------------------------------------

    /// Lower `expr`. `expected` steers numeric literals (an integer literal is a
    /// `number` where one is expected). `statement`: the value is unused.
    fn expression(
        &mut self,
        f: &mut Fx,
        expr: &Expression<'_>,
        expected: Option<&Type>,
        statement: bool,
    ) -> Option<Val> {
        deeper(|| self.expression_here(f, expr, expected, statement))
    }

    fn expression_here(
        &mut self,
        f: &mut Fx,
        expr: &Expression<'_>,
        expected: Option<&Type>,
        statement: bool,
    ) -> Option<Val> {
        match expr {
            Expression::ParenthesizedExpression(p) => {
                self.expression(f, &p.expression, expected, statement)
            }
            Expression::BooleanLiteral(b) => {
                Some(self.constant(f, Constant::Bool(b.value), Type::Bool))
            }
            Expression::StringLiteral(s) => {
                Some(self.constant(f, Constant::Str(s.value.display().to_string()), Type::Str))
            }
            Expression::NumericLiteral(n) => {
                let (constant, ty) =
                    number_constant(n.value, n.raw.as_ref().map(|r| r.as_str()), expected);
                Some(self.constant(f, constant, ty))
            }
            Expression::Identifier(id) => match lookup(f, id.name.as_str()) {
                Some(local) => Some((local.reg, local.ty)),
                None => match self.constant_named(id.name.as_str()) {
                    Some(constant) => {
                        let ty = constant.ty();
                        Some(self.constant(f, constant, ty))
                    }
                    None => {
                        self.unknown_name(f, id.span, id.name.as_str());
                        None
                    }
                },
            },
            Expression::ArrayExpression(a) => self.array_literal(f, a, expected),
            Expression::NewExpression(n) => self.new_expression(f, n, expected),
            Expression::TSNonNullExpression(n) => {
                self.expression(f, &n.expression, expected, statement)
            }
            Expression::ComputedMemberExpression(member) => {
                let base = self.place(f, &member.object)?;
                let place = self.element_place(f, base, &member.expression, member.span)?;
                Some(self.read(f, &place))
            }
            Expression::ArrowFunctionExpression(a) => {
                self.err(a.span, "this expression is not supported: script classes have no arrow functions, so write a method or a `function` outside the class");
                None
            }
            Expression::FunctionExpression(e) => {
                self.err(
                    e.span,
                    "this expression is not supported: declare the `function` outside the class",
                );
                None
            }
            Expression::ObjectExpression(o) => {
                self.err(o.span, "object literals are not supported in script classes: use fields, a `Map` or an array");
                None
            }
            Expression::ThisExpression(t) => {
                self.err(
                    t.span,
                    "`this` can only be used to reach a field or method: `this.name`",
                );
                None
            }
            Expression::StaticMemberExpression(member) => self.member(f, member),
            Expression::CallExpression(call) => self.call(f, call, statement),
            Expression::AwaitExpression(a) => self.await_expression(f, a),
            Expression::UnaryExpression(u) => self.unary(f, u, expected),
            Expression::BinaryExpression(b) => self.binary(f, b, expected),
            Expression::LogicalExpression(l) => self.logical(f, l),
            Expression::ConditionalExpression(c) => self.conditional(f, c, expected),
            Expression::AssignmentExpression(a) => self.assignment(f, a),
            Expression::UpdateExpression(u) => self.update(f, u),
            Expression::TSAsExpression(a) => self.convert(f, a),
            Expression::TemplateLiteral(t) => {
                self.unsupported(
                    t.span,
                    "template literals: join strings with `+` and convert with `x as string`",
                );
                None
            }
            other => {
                self.unsupported(other.span(), "this expression");
                None
            }
        }
    }

    fn unknown_name(&mut self, f: &Fx, span: Span, name: &str) {
        let hint = if self.fields.iter().any(|field| field == name) {
            format!(" (did you mean `this.{name}`?)")
        } else {
            meant(name, f.names.iter().map(String::as_str))
        };
        self.err(span, format!("unknown name `{name}`{hint}"));
    }

    fn constant(&mut self, f: &mut Fx, constant: Constant, ty: Type) -> Val {
        let loaded = self.modb.load_constant(&mut f.b, constant);
        match self.built(loaded) {
            Some(value) => value,
            None => (0, ty),
        }
    }

    /// `this.name` read, or a getter native on a value or component.
    fn member(
        &mut self,
        f: &mut Fx,
        member: &oxc_ast::ast::StaticMemberExpression<'_>,
    ) -> Option<Val> {
        let name = member.property.name.as_str();
        if matches!(member.object, Expression::ThisExpression(_)) {
            if self.no_this(f, member.span) {
                return None;
            }
            if let Some((var, ty)) = self.this_field(name) {
                let dst = self.load_var(f, var);
                return Some((dst, ty));
            }
            return match name {
                "entity" => {
                    let dst = self.new_reg(f, Type::Entity);
                    self.emit(f, Instr::SelfEntity { dst });
                    Some((dst, Type::Entity))
                }
                "time" => {
                    let dst = self.new_reg(f, Type::Float);
                    self.emit(f, Instr::Now { dst });
                    Some((dst, Type::Float))
                }
                _ if self.methods.contains_key(name) => {
                    self.err(member.span, format!("`this.{name}` is a method: call it"));
                    None
                }
                _ => {
                    let hint = meant(name, self.fields.iter().map(String::as_str));
                    self.err(
                        member.span,
                        format!("the class has no field `{name}`{hint}"),
                    );
                    None
                }
            };
        }
        let (receiver, ty) = self.expression(f, &member.object, None, false)?;
        if let Some(property) = self.collection_property(f, receiver, &ty, name, member.span) {
            return property;
        }
        let receiver_type = match &ty {
            Type::Component(t) | Type::Object(t) => t.clone(),
            other => {
                self.err(
                    member.span,
                    format!(
                        "`{}` has no property `{name}`",
                        crate::declarations::ts_type(other)
                    ),
                );
                return None;
            }
        };
        let Some(native) = self
            .native(&receiver_type, name)
            .filter(|n| n.sig.params.len() == 1 && n.sig.ret != Type::Unit)
        else {
            self.err(
                member.span,
                format!("`{receiver_type}` has no property `{name}`"),
            );
            return None;
        };
        let ret = native.sig.ret.clone();
        let called = self.modb.call_native(&mut f.b, &native.name, &[receiver]);
        let dst = self.built(called)?.unwrap_or(0);
        Some((dst, ret))
    }

    fn call(
        &mut self,
        f: &mut Fx,
        call: &oxc_ast::ast::CallExpression<'_>,
        statement: bool,
    ) -> Option<Val> {
        self.at(f, call.span);
        if call.optional || call.type_arguments.is_some() {
            self.unsupported(call.span, "optional chaining and explicit type arguments");
            return None;
        }
        let args: Vec<&Expression<'_>> = call
            .arguments
            .iter()
            .filter_map(Argument::as_expression)
            .collect();
        if args.len() != call.arguments.len() {
            self.unsupported(call.span, "spread arguments");
            return None;
        }
        match &call.callee {
            Expression::Identifier(id) if id.name.as_str() == "wait" => {
                self.err(
                    call.span,
                    "`wait(..)` must be awaited: `await wait(seconds)` in an `async` method",
                );
                None
            }
            Expression::Identifier(id)
                if lookup(f, id.name.as_str()).is_none()
                    && self.function_named(id.name.as_str()).is_some() =>
            {
                let sig = self.function_named(id.name.as_str())?;
                self.call_sig(f, call.span, id.name.as_str(), sig, &args, false)
            }
            Expression::Identifier(id) => {
                self.unknown_name(f, call.span, id.name.as_str());
                None
            }
            Expression::StaticMemberExpression(member) => {
                let name = member.property.name.as_str();
                if name == "from"
                    && args.len() == 1
                    && matches!(&member.object, Expression::Identifier(i) if i.name == "Array")
                {
                    return self.copy_of(f, args[0]);
                }
                // this.method(..): a call to a method of the class.
                if matches!(member.object, Expression::ThisExpression(_)) {
                    return self.call_method(f, call.span, name, &args, false);
                }
                // ns.fn(..): a native; value.fn(..): a native with the value as receiver.
                if let Expression::Identifier(ns) = &member.object {
                    if lookup(f, ns.name.as_str()).is_none()
                        && self.constant_named(ns.name.as_str()).is_none()
                    {
                        let Some(native) = self.native(ns.name.as_str(), name) else {
                            self.no_native(call.span, ns.name.as_str(), name);
                            return None;
                        };
                        return self.call_native(f, call.span, &native, None, &args, statement);
                    }
                }
                let place = self.place(f, &member.object)?;
                if matches!(place.ty(), Type::List(_) | Type::Map(..)) {
                    return self.collection_method(f, place, name, &args, call.span, statement);
                }
                let (receiver, ty) = self.read(f, &place);
                let receiver_type = match &ty {
                    Type::Component(t) | Type::Object(t) => t.clone(),
                    other => {
                        self.err(
                            call.span,
                            format!(
                                "`{}` has no method `{name}`",
                                crate::declarations::ts_type(other)
                            ),
                        );
                        return None;
                    }
                };
                let Some(native) = self.native(&receiver_type, name) else {
                    self.err(
                        call.span,
                        format!("`{receiver_type}` has no method `{name}`"),
                    );
                    return None;
                };
                self.call_native(
                    f,
                    call.span,
                    &native,
                    Some((receiver, ty)),
                    &args,
                    statement,
                )
            }
            other => {
                self.unsupported(other.span(), "calling this expression");
                None
            }
        }
    }

    fn call_method(
        &mut self,
        f: &mut Fx,
        span: Span,
        name: &str,
        args: &[&Expression<'_>],
        awaited: bool,
    ) -> Option<Val> {
        if self.no_this(f, span) {
            return None;
        }
        let Some(sig) = self.methods.get(name).cloned() else {
            let hint = meant(name, self.methods.keys().map(String::as_str));
            self.err(span, format!("the class has no method `{name}`{hint}"));
            return None;
        };
        self.call_sig(f, span, name, sig, args, awaited)
    }

    /// Call a method or a function.
    fn call_sig(
        &mut self,
        f: &mut Fx,
        span: Span,
        name: &str,
        sig: MethodSig,
        args: &[&Expression<'_>],
        awaited: bool,
    ) -> Option<Val> {
        if sig.is_async && !awaited {
            self.err(span, format!("`{name}` is async: call it with `await`"));
            return None;
        }
        if !sig.is_async && awaited {
            self.err(span, format!("`{name}` is not async: remove the `await`"));
            return None;
        }
        if sig.is_async && !f.is_async {
            self.err(span, "only an `async` method can await");
            return None;
        }
        let regs = self.arguments(f, span, name, &sig.params, args)?;
        let called = self.modb.call(&mut f.b, sig.handle, &regs);
        let dst = self.built(called)?;
        Some((dst.unwrap_or(0), sig.ret))
    }

    /// Lower `args` against `params`.
    fn arguments(
        &mut self,
        f: &mut Fx,
        span: Span,
        what: &str,
        params: &[Type],
        args: &[&Expression<'_>],
    ) -> Option<Vec<Reg>> {
        if args.len() != params.len() {
            self.err(
                span,
                format!(
                    "`{what}` takes {} argument(s), got {}",
                    params.len(),
                    args.len()
                ),
            );
            return None;
        }
        let mut regs = Vec::new();
        let mut ok = true;
        for (arg, param) in args.iter().zip(params) {
            match self.expression(f, arg, Some(param), false) {
                Some((reg, ty)) if ty == *param => regs.push(reg),
                Some((_, ty)) => {
                    self.mismatch(arg.span(), param, &ty);
                    ok = false;
                }
                None => ok = false,
            }
        }
        ok.then_some(regs)
    }

    fn call_native(
        &mut self,
        f: &mut Fx,
        span: Span,
        native: &pulsar_script_vm::NativeFn,
        receiver: Option<Val>,
        args: &[&Expression<'_>],
        _statement: bool,
    ) -> Option<Val> {
        let mut params: &[Param] = &native.sig.params;
        let mut regs = Vec::new();
        if let Some((reg, ty)) = receiver {
            let Some(first) = params.first() else {
                self.err(span, format!("`{}` takes no receiver", native.name));
                return None;
            };
            if first.ty != ty {
                self.err(
                    span,
                    format!(
                        "`{}` needs a `{}` receiver",
                        native.name,
                        crate::declarations::ts_type(&first.ty)
                    ),
                );
                return None;
            }
            regs.push(reg);
            params = &params[1..];
        }
        let types: Vec<Type> = params.iter().map(|p| p.ty.clone()).collect();
        let rest = self.arguments(f, span, &native.name, &types, args)?;
        regs.extend(rest);
        let ret = native.sig.ret.clone();
        let called = self.modb.call_native(&mut f.b, &native.name, &regs);
        let dst = self.built(called)?;
        Some((dst.unwrap_or(0), ret))
    }

    fn await_expression(
        &mut self,
        f: &mut Fx,
        a: &oxc_ast::ast::AwaitExpression<'_>,
    ) -> Option<Val> {
        if !f.is_async {
            self.err(a.span, "`await` is only allowed in an `async` method");
            return None;
        }
        let Expression::CallExpression(call) = &a.argument else {
            self.err(
                a.span,
                "only `await wait(seconds)` and `await this.method()` are supported",
            );
            return None;
        };
        let args: Vec<&Expression<'_>> = call
            .arguments
            .iter()
            .filter_map(Argument::as_expression)
            .collect();
        match &call.callee {
            Expression::Identifier(id) if id.name.as_str() == "wait" => {
                if args.len() != 1 {
                    self.err(call.span, "`wait` takes one argument: seconds");
                    return None;
                }
                let regs = self.arguments(f, call.span, "wait", &[Type::Float], &args)?;
                self.at(f, a.span);
                f.b.wait(regs[0]);
                Some((0, Type::Unit))
            }
            Expression::StaticMemberExpression(member)
                if matches!(member.object, Expression::ThisExpression(_)) =>
            {
                self.at(f, a.span);
                self.call_method(f, call.span, member.property.name.as_str(), &args, true)
            }
            Expression::Identifier(id) if self.function_named(id.name.as_str()).is_some() => {
                let sig = self.function_named(id.name.as_str())?;
                self.at(f, a.span);
                self.call_sig(f, call.span, id.name.as_str(), sig, &args, true)
            }
            _ => {
                self.err(
                    a.span,
                    "only `await wait(seconds)`, `await this.method()` and an `async` function can be awaited",
                );
                None
            }
        }
    }

    fn unary(
        &mut self,
        f: &mut Fx,
        u: &oxc_ast::ast::UnaryExpression<'_>,
        expected: Option<&Type>,
    ) -> Option<Val> {
        match u.operator {
            UnaryOperator::UnaryNegation => {
                if let Expression::NumericLiteral(n) = &u.argument {
                    let (constant, ty) =
                        number_constant(-n.value, n.raw.as_ref().map(|r| r.as_str()), expected);
                    return Some(self.constant(f, constant, ty));
                }
                let (reg, ty) = self.expression(f, &u.argument, expected, false)?;
                if !ty.is_numeric() {
                    self.err(u.span, "unary `-` needs a number");
                    return None;
                }
                let dst = self.new_reg(f, ty.clone());
                self.emit(
                    f,
                    Instr::Unary {
                        op: UnOp::Neg,
                        dst,
                        src: reg,
                    },
                );
                Some((dst, ty))
            }
            UnaryOperator::UnaryPlus => self.expression(f, &u.argument, expected, false),
            UnaryOperator::LogicalNot => {
                let reg = self.boolean(f, &u.argument)?;
                let dst = self.new_reg(f, Type::Bool);
                self.emit(
                    f,
                    Instr::Unary {
                        op: UnOp::Not,
                        dst,
                        src: reg,
                    },
                );
                Some((dst, Type::Bool))
            }
            _ => {
                self.unsupported(u.span, "this operator");
                None
            }
        }
    }

    /// Both operands, steering a numeric literal by the other side's type.
    fn operands(
        &mut self,
        f: &mut Fx,
        left: &Expression<'_>,
        right: &Expression<'_>,
        hint: Option<&Type>,
    ) -> Option<(Val, Val)> {
        if is_number_literal(left) && !is_number_literal(right) {
            let r = self.expression(f, right, hint, false)?;
            let l = self.expression(f, left, Some(&r.1), false)?;
            return Some((l, r));
        }
        let l = self.expression(f, left, hint, false)?;
        let hint = if is_number_literal(right) {
            Some(&l.1)
        } else {
            None
        };
        let r = self.expression(f, right, hint, false)?;
        Some((l, r))
    }

    fn binary(
        &mut self,
        f: &mut Fx,
        b: &oxc_ast::ast::BinaryExpression<'_>,
        expected: Option<&Type>,
    ) -> Option<Val> {
        let arithmetic = matches!(
            b.operator,
            BinaryOperator::Addition
                | BinaryOperator::Subtraction
                | BinaryOperator::Multiplication
                | BinaryOperator::Division
                | BinaryOperator::Remainder
        );
        let hint = if arithmetic {
            expected.filter(|t| t.is_numeric())
        } else {
            None
        };
        let (left, right) = self.operands(f, &b.left, &b.right, hint)?;
        self.at(f, b.span);
        let op = match b.operator {
            BinaryOperator::Addition => BinOp::Add,
            BinaryOperator::Subtraction => BinOp::Sub,
            BinaryOperator::Multiplication => BinOp::Mul,
            BinaryOperator::Division => BinOp::Div,
            BinaryOperator::Remainder => BinOp::Rem,
            BinaryOperator::LessThan => BinOp::Lt,
            BinaryOperator::LessEqualThan => BinOp::Le,
            BinaryOperator::GreaterThan => BinOp::Gt,
            BinaryOperator::GreaterEqualThan => BinOp::Ge,
            BinaryOperator::Equality | BinaryOperator::StrictEquality => BinOp::Eq,
            BinaryOperator::Inequality | BinaryOperator::StrictInequality => BinOp::Ne,
            _ => {
                self.unsupported(b.span, "this operator");
                return None;
            }
        };
        self.binary_op(f, b.span, op, left, right)
    }

    fn binary_op(
        &mut self,
        f: &mut Fx,
        span: Span,
        op: BinOp,
        left: Val,
        right: Val,
    ) -> Option<Val> {
        if left.1 != right.1 {
            self.err(
                span,
                format!(
                    "the operands have different types (`{}` and `{}`){}",
                    crate::declarations::ts_type(&left.1),
                    crate::declarations::ts_type(&right.1),
                    if left.1.is_numeric() && right.1.is_numeric() {
                        ": convert one with `x as number` or `x as int`"
                    } else if left.1 == Type::Str || right.1 == Type::Str {
                        ": convert the other with `x as string`"
                    } else {
                        ""
                    }
                ),
            );
            return None;
        }
        let ty = left.1.clone();
        let Some(result) = binary_result(op, &ty) else {
            self.err(
                span,
                format!(
                    "this operator does not apply to `{}`{}",
                    crate::declarations::ts_type(&ty),
                    if matches!(ty, Type::Object(_)) {
                        ": use the type's methods (`a.add(b)`, `a.eq(b)`)"
                    } else {
                        ""
                    }
                ),
            );
            return None;
        };
        let dst = self.new_reg(f, result.clone());
        self.emit(
            f,
            Instr::Binary {
                op,
                dst,
                a: left.0,
                b: right.0,
            },
        );
        Some((dst, result))
    }

    fn logical(&mut self, f: &mut Fx, l: &oxc_ast::ast::LogicalExpression<'_>) -> Option<Val> {
        if l.operator == LogicalOperator::Coalesce {
            return self.coalesce(f, &l.left, &l.right, l.span);
        }
        let left = self.boolean(f, &l.left)?;
        let result = self.new_reg(f, Type::Bool);
        self.emit(
            f,
            Instr::Move {
                dst: result,
                src: left,
            },
        );
        // `&&` evaluates the right side when the left is true, `||` when false.
        let (right_start, end) = (f.b.new_label(), f.b.new_label());
        match l.operator {
            LogicalOperator::And => f.b.branch(left, right_start, end),
            _ => f.b.branch(left, end, right_start),
        };
        f.b.bind(right_start);
        let right = self.boolean(f, &l.right)?;
        self.emit(
            f,
            Instr::Move {
                dst: result,
                src: right,
            },
        );
        f.b.bind(end);
        Some((result, Type::Bool))
    }

    fn conditional(
        &mut self,
        f: &mut Fx,
        c: &oxc_ast::ast::ConditionalExpression<'_>,
        expected: Option<&Type>,
    ) -> Option<Val> {
        let cond = self.boolean(f, &c.test)?;
        let (then, otherwise, end) = (f.b.new_label(), f.b.new_label(), f.b.new_label());
        f.b.branch(cond, then, otherwise);
        f.b.bind(then);
        let (a, ty) = self.expression(f, &c.consequent, expected, false)?;
        let result = self.new_reg(f, ty.clone());
        self.emit(
            f,
            Instr::Move {
                dst: result,
                src: a,
            },
        );
        f.b.jump(end);
        f.b.bind(otherwise);
        let (b, other) = self.expression(f, &c.alternate, Some(&ty), false)?;
        if other != ty {
            self.mismatch(c.alternate.span(), &ty, &other);
            return None;
        }
        self.emit(
            f,
            Instr::Move {
                dst: result,
                src: b,
            },
        );
        f.b.bind(end);
        Some((result, ty))
    }

    /// `x as int`, `x as number`, `x as string`.
    fn convert(&mut self, f: &mut Fx, a: &oxc_ast::ast::TSAsExpression<'_>) -> Option<Val> {
        let target = self.resolve_type(&a.type_annotation)?;
        let (reg, ty) = self.expression(f, &a.expression, Some(&target), false)?;
        if ty == target {
            return Some((reg, ty));
        }
        let op = match (&ty, &target) {
            (Type::Int, Type::Float) => UnOp::IntToFloat,
            (Type::Float, Type::Int) => UnOp::FloatToInt,
            (Type::Int | Type::Float | Type::Bool, Type::Str) => UnOp::ToStr,
            _ => {
                self.err(
                    a.span,
                    format!(
                        "cannot convert `{}` to `{}`",
                        crate::declarations::ts_type(&ty),
                        crate::declarations::ts_type(&target)
                    ),
                );
                return None;
            }
        };
        let dst = self.new_reg(f, target.clone());
        self.emit(f, Instr::Unary { op, dst, src: reg });
        Some((dst, target))
    }

    // ---- assignment ------------------------------------------------------------------------

    fn assignment(
        &mut self,
        f: &mut Fx,
        a: &oxc_ast::ast::AssignmentExpression<'_>,
    ) -> Option<Val> {
        let target = self.target(f, &a.left)?;
        let current = target.ty().clone();
        let value = match a.operator {
            AssignmentOperator::Assign => {
                let (reg, ty) = self.expression(f, &a.right, Some(&current), false)?;
                if ty != current {
                    self.mismatch(a.right.span(), &current, &ty);
                    return None;
                }
                self.stored_from(f, &a.right);
                if let Place::Local(local, ty) = &target {
                    if is_collection(ty) && self.is_copy(&a.right) {
                        f.shared
                            .insert(*local, "this one was copied from another variable or field");
                    }
                }
                (reg, ty)
            }
            op => {
                let bin = match op {
                    AssignmentOperator::Addition => BinOp::Add,
                    AssignmentOperator::Subtraction => BinOp::Sub,
                    AssignmentOperator::Multiplication => BinOp::Mul,
                    AssignmentOperator::Division => BinOp::Div,
                    AssignmentOperator::Remainder => BinOp::Rem,
                    _ => {
                        self.unsupported(a.span, "this assignment operator");
                        return None;
                    }
                };
                let old = self.read(f, &target);
                let right = self.expression(f, &a.right, Some(&current), false)?;
                self.binary_op(f, a.span, bin, old, right)?
            }
        };
        if value.1 != current {
            self.mismatch(a.span, &current, &value.1);
            return None;
        }
        self.at(f, a.span);
        self.write(f, &target, value.0);
        Some(value)
    }

    fn update(&mut self, f: &mut Fx, u: &oxc_ast::ast::UpdateExpression<'_>) -> Option<Val> {
        let target = self.simple_target(f, &u.argument)?;
        let ty = target.ty().clone();
        if !ty.is_numeric() {
            self.err(u.span, "`++` and `--` need a number");
            return None;
        }
        let old = self.read(f, &target);
        let one = match ty {
            Type::Int => self.constant(f, Constant::Int(1), Type::Int),
            _ => self.constant(f, Constant::Float(1.0), Type::Float),
        };
        let op = if u.operator == UpdateOperator::Increment {
            BinOp::Add
        } else {
            BinOp::Sub
        };
        let new = self.binary_op(f, u.span, op, old.clone(), one)?;
        // A postfix update yields the old value, so keep it in its own register.
        let previous = if u.prefix {
            None
        } else {
            let keep = self.new_reg(f, ty.clone());
            self.emit(
                f,
                Instr::Move {
                    dst: keep,
                    src: old.0,
                },
            );
            Some(keep)
        };
        self.write(f, &target, new.0);
        Some((previous.unwrap_or(new.0), ty))
    }

    fn target(&mut self, f: &mut Fx, target: &AssignmentTarget<'_>) -> Option<Place> {
        match target.as_simple_assignment_target() {
            Some(simple) => self.simple_target(f, simple),
            None => {
                self.unsupported(target.span(), "destructuring assignment");
                None
            }
        }
    }

    fn simple_target(&mut self, f: &mut Fx, target: &SimpleAssignmentTarget<'_>) -> Option<Place> {
        match target {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                match lookup(f, id.name.as_str()) {
                    Some(local) if local.mutable => Some(Place::Local(local.reg, local.ty)),
                    Some(_) => {
                        self.err(id.span, format!("`{}` is a `const`", id.name));
                        None
                    }
                    None => {
                        self.unknown_name(f, id.span, id.name.as_str());
                        None
                    }
                }
            }
            SimpleAssignmentTarget::StaticMemberExpression(member)
                if matches!(member.object, Expression::ThisExpression(_)) =>
            {
                let name = member.property.name.as_str();
                if self.no_this(f, member.span) {
                    return None;
                }
                if self.own_components.contains_key(name) {
                    self.err(
                        member.span,
                        format!("`this.{name}` is bound by the engine and cannot be assigned"),
                    );
                    return None;
                }
                match self.modb.variable(name) {
                    Some((var, ty)) => Some(Place::Field(var, ty.clone())),
                    None => {
                        let hint = meant(name, self.fields.iter().map(String::as_str));
                        self.err(
                            member.span,
                            format!("the class has no field `{name}`{hint}"),
                        );
                        None
                    }
                }
            }
            SimpleAssignmentTarget::ComputedMemberExpression(member) => {
                let base = self.place(f, &member.object)?;
                if !self.may_change(f, &base, member.span) {
                    return None;
                }
                match self.element_place(f, base, &member.expression, member.span)? {
                    Place::Value(..) => {
                        self.err(
                            member.span,
                            "an element of a tuple cannot be assigned: assign the whole tuple",
                        );
                        None
                    }
                    place => Some(place),
                }
            }
            SimpleAssignmentTarget::StaticMemberExpression(member) => {
                self.err(member.span, "only the class's own fields can be assigned: replace a part of a value with its `with_..` method");
                None
            }
            other => {
                self.unsupported(other.span(), "this assignment target");
                None
            }
        }
    }
}

/// The names a constant's initializer mentions.
fn names_in<'e>(expr: &'e Expression<'_>) -> Vec<&'e str> {
    match expr {
        Expression::Identifier(id) => vec![id.name.as_str()],
        Expression::ParenthesizedExpression(p) => names_in(&p.expression),
        Expression::ArrayExpression(a) => a
            .elements
            .iter()
            .filter_map(ArrayExpressionElement::as_expression)
            .flat_map(names_in)
            .collect(),
        Expression::NewExpression(n) => n
            .arguments
            .iter()
            .filter_map(Argument::as_expression)
            .flat_map(names_in)
            .collect(),
        _ => Vec::new(),
    }
}

fn lookup(f: &Fx, name: &str) -> Option<Local> {
    f.b.lookup(name).cloned()
}

fn is_number_literal(e: &Expression<'_>) -> bool {
    numeric_literal(e).is_some()
}

/// The value of a number literal, possibly negated or parenthesized.
fn numeric_literal(e: &Expression<'_>) -> Option<f64> {
    match e {
        Expression::NumericLiteral(n) => Some(n.value),
        Expression::ParenthesizedExpression(p) => numeric_literal(&p.expression),
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::UnaryNegation => {
            numeric_literal(&u.argument).map(|v| -v)
        }
        _ => None,
    }
}

/// A number literal as a constant: an integer literal is an `int` unless a
/// `number` is expected; anything with a fraction or exponent is a `number`.
fn number_constant(value: f64, raw: Option<&str>, expected: Option<&Type>) -> (Constant, Type) {
    let integral_syntax = raw.is_none_or(|r| {
        let r = r.to_ascii_lowercase();
        r.starts_with("0x") || r.starts_with("0b") || r.starts_with("0o") || !r.contains(['.', 'e'])
    });
    let as_int = integral_syntax
        && value.fract() == 0.0
        && value.abs() < 9.2e18
        && !matches!(expected, Some(Type::Float));
    if as_int {
        (Constant::Int(value as i64), Type::Int)
    } else {
        (Constant::Float(value), Type::Float)
    }
}

/// `@ownComponent`.
fn is_own_component(expression: &Expression<'_>) -> bool {
    matches!(expression, Expression::Identifier(i) if i.name.as_str() == "ownComponent")
}

/// `name("a", "b")`: the callee and its string arguments.
fn string_call<'a>(expression: &'a Expression<'_>) -> Option<(&'a str, Vec<&'a str>)> {
    let Expression::CallExpression(call) = expression else {
        return None;
    };
    let Expression::Identifier(callee) = &call.callee else {
        return None;
    };
    let args = call
        .arguments
        .iter()
        .map(|argument| match argument.as_expression()? {
            Expression::StringLiteral(s) => s.value.as_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some((callee.name.as_str(), args))
}

/// Whether it says where a method runs ([`Cx::remote`]). The others are for
/// the events that it handles.
fn is_remote(decorator: &Decorator<'_>) -> bool {
    let callee = match &decorator.expression {
        Expression::CallExpression(call) => &call.callee,
        other => other,
    };
    matches!(callee, Expression::Identifier(i) if matches!(i.name.as_str(), "runsOn" | "unreliable"))
}

/// `@renamedFrom("old")` -> `renamedFrom` and `old`.
fn decorator_call<'a>(expression: &'a Expression<'_>) -> Option<(&'a str, Option<String>)> {
    let Expression::CallExpression(call) = expression else {
        return None;
    };
    let Expression::Identifier(callee) = &call.callee else {
        return None;
    };
    let argument = match call.arguments.as_slice() {
        [] => None,
        [one] => match one.as_expression()? {
            Expression::StringLiteral(s) => Some(s.value.as_str()?.to_owned()),
            _ => return None,
        },
        _ => return None,
    };
    Some((callee.name.as_str(), argument))
}

/// Whether control cannot continue past `statement`.
fn terminates(statement: &Statement<'_>) -> bool {
    match statement {
        Statement::ReturnStatement(_) => true,
        Statement::BlockStatement(b) => b.body.iter().any(terminates),
        Statement::IfStatement(i) => i
            .alternate
            .as_ref()
            .is_some_and(|alt| terminates(&i.consequent) && terminates(alt)),
        _ => false,
    }
}
