//! What a file declares beside the class: imports, functions, constants and
//! type aliases. An imported file holds nothing else, and what a class uses of
//! it becomes part of the class's module.

use std::collections::{BTreeMap, HashMap, HashSet};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Declaration, Function, ImportDeclarationSpecifier, Program, Statement, TSType,
    VariableDeclaration, VariableDeclarationKind,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};

/// The files a class may import.
pub struct Sources<'a> {
    /// The class's folder, relative to the project's `src`, `/`-separated.
    pub dir: &'a str,
    /// The text of a file by its path relative to `src`.
    pub read: &'a dyn Fn(&str) -> Option<String>,
}

/// The path, relative to `src`, that `specifier` names when written in a file
/// of the folder `dir`; `None` if it is not a relative path inside `src`.
pub(super) fn resolve(dir: &str, specifier: &str) -> Option<String> {
    if !(specifier.starts_with("./") || specifier.starts_with("../")) {
        return None;
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in specifier.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other if other.contains(['\\', ':']) => return None,
            other => parts.push(other),
        }
    }
    let path = parts.join("/");
    let path = path.strip_suffix(".js").unwrap_or(&path);
    if path.ends_with(".ts") {
        Some(path.to_owned())
    } else {
        Some(format!("{path}.ts"))
    }
}

pub(super) fn folder(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// Every file reachable from `source` (a file of the folder `dir`) by
/// imports, by path. A file that cannot be read is left out: the import of it
/// is what reports that.
pub(super) fn reachable(source: &str, sources: &Sources<'_>) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut tried = HashSet::new();
    let mut pending: Vec<(String, String)> = imported(source)
        .into_iter()
        .map(|specifier| (sources.dir.to_owned(), specifier))
        .collect();
    while let Some((dir, specifier)) = pending.pop() {
        let Some(path) = resolve(&dir, &specifier) else {
            continue;
        };
        if !tried.insert(path.clone()) {
            continue;
        }
        if let Some(text) = (sources.read)(&path) {
            let dir = folder(&path).to_owned();
            pending.extend(imported(&text).into_iter().map(|s| (dir.clone(), s)));
            found.insert(path, text);
        }
    }
    found
}

fn imported(source: &str) -> Vec<String> {
    let allocator = Allocator::default();
    let (program, _) = parse(&allocator, source);
    program
        .body
        .iter()
        .filter_map(|statement| match statement {
            Statement::ImportDeclaration(i) => i.source.value.as_str().map(str::to_owned),
            _ => None,
        })
        .collect()
}

/// An import of `names` from the file at `path`.
pub(super) struct Import {
    /// `(name here, name there, where, types only)`.
    pub names: Vec<(String, String, Span)>,
    pub path: Option<String>,
    pub span: Span,
}

/// What one file declares beside the class.
#[derive(Default)]
pub(super) struct Items<'p> {
    pub imports: Vec<Import>,
    pub functions: Vec<(&'p Function<'p>, bool)>,
    pub consts: Vec<(&'p VariableDeclaration<'p>, bool)>,
    pub types: HashMap<String, (&'p TSType<'p>, bool)>,
}

/// Why a top-level statement is not an item.
pub(super) type Refused = (Span, &'static str);

impl<'p> Items<'p> {
    /// Take `statement` if it is an import, function, constant, type or
    /// interface; `Ok(false)` if it is something else.
    pub fn take(&mut self, statement: &'p Statement<'p>, dir: &str) -> Result<bool, Refused> {
        match statement {
            Statement::ImportDeclaration(i) => {
                let specifier = i.source.value.as_str().unwrap_or_default();
                let path = resolve(dir, specifier);
                if path.is_none() {
                    return Err((
                        i.span,
                        "imports are not supported from packages: import a file of the project with a relative path like `./helpers`",
                    ));
                }
                let mut names = Vec::new();
                for one in i.specifiers.iter().flatten() {
                    match one {
                        ImportDeclarationSpecifier::ImportSpecifier(s) => names.push((
                            s.local.name.as_str().to_owned(),
                            s.imported.name().to_string(),
                            s.span,
                        )),
                        other => {
                            return Err((
                                other.span(),
                                "import by name: `import { name } from \"./file\"`",
                            ))
                        }
                    }
                }
                self.imports.push(Import {
                    names,
                    path,
                    span: i.span,
                });
            }
            Statement::ExportDeclaration(e) => match &e.declaration {
                Declaration::FunctionDeclaration(function) => {
                    self.functions.push((function, true));
                }
                Declaration::VariableDeclaration(d) => self.constant(d, true)?,
                Declaration::TSTypeAliasDeclaration(t) => {
                    self.types
                        .insert(t.id.name.as_str().to_owned(), (&t.type_annotation, true));
                }
                Declaration::TSInterfaceDeclaration(_) => {}
                _ => return Ok(false),
            },
            Statement::FunctionDeclaration(function) => self.functions.push((function, false)),
            Statement::VariableDeclaration(d) => self.constant(d, false)?,
            Statement::TSTypeAliasDeclaration(t) => {
                self.types
                    .insert(t.id.name.as_str().to_owned(), (&t.type_annotation, false));
            }
            // Interfaces are checked by the editor; they carry no behaviour.
            Statement::TSInterfaceDeclaration(_) | Statement::EmptyStatement(_) => {}
            Statement::ExportNamedDeclaration(e) => {
                return Err((e.span, "export where it is declared: `export function ..`"))
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn constant(
        &mut self,
        declaration: &'p VariableDeclaration<'p>,
        exported: bool,
    ) -> Result<(), Refused> {
        if declaration.kind != VariableDeclarationKind::Const {
            return Err((
                declaration.span,
                "a variable outside the class must be a `const`: what changes belongs in a field",
            ));
        }
        self.consts.push((declaration, exported));
        Ok(())
    }
}

/// The deepest brackets read.
const MAX_NESTING: usize = 256;

/// Where `text` opens a bracket nested deeper than [`MAX_NESTING`]. Brackets in
/// comments and strings do not count.
fn too_deep(text: &str) -> Option<u32> {
    let bytes = text.as_bytes();
    let (mut at, mut depth) = (0, 0usize);
    while at < bytes.len() {
        let next = bytes.get(at + 1).copied();
        match bytes[at] {
            b'/' if next == Some(b'/') => {
                while at < bytes.len() && bytes[at] != b'\n' {
                    at += 1;
                }
            }
            b'/' if next == Some(b'*') => {
                at += 2;
                while at < bytes.len() && !bytes[at..].starts_with(b"*/") {
                    at += 1;
                }
                at += 1;
            }
            quote @ (b'\'' | b'"' | b'`') => {
                at += 1;
                // A quote alone, as in a pattern, ends with its line.
                while at < bytes.len() && bytes[at] != quote {
                    if bytes[at] == b'\n' && quote != b'`' {
                        break;
                    }
                    at += 1 + usize::from(bytes[at] == b'\\');
                }
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                if depth > MAX_NESTING {
                    return Some(u32::try_from(at).unwrap_or(u32::MAX));
                }
            }
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        at += 1;
    }
    None
}

/// Parse `text`, which must outlive the tree, into `allocator`.
pub(super) fn parse<'p>(
    allocator: &'p Allocator,
    text: &'p str,
) -> (Program<'p>, Vec<(String, u32, u32)>) {
    // The parser calls itself for every bracket and has no limit of its own.
    if let Some(at) = too_deep(text) {
        let parsed = Parser::new(allocator, "", SourceType::ts()).parse();
        let why = format!("brackets nest more than {MAX_NESTING} deep");
        return (parsed.program, vec![(why, at, at + 1)]);
    }
    let parsed = Parser::new(allocator, text, SourceType::ts()).parse();
    let errors = parsed
        .diagnostics
        .errors()
        .map(|error| {
            let (offset, len) = error
                .labels
                .first()
                .map_or((0, 0), |label| (label.offset(), label.len()));
            (error.message.to_string(), offset, offset + len)
        })
        .collect();
    (parsed.program, errors)
}
