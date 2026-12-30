//! Compiling a project's TypeScript classes.

use engine_fs::virtual_fs as vfs;
use std::path::{Path, PathBuf};

use plugin_editor_api::{CompileDiagnostic, DiagnosticSeverity, NativeRegistry};
use pulsar_script_ts::{
    check_module, compile_class_with, ClassSchema, ClassSource, Compiled, Severity, Sources,
};

pub const CLASS_FILE: &str = "class.ts";
pub const SCHEMA_FILE: &str = "class.schema.json";
pub(crate) const LANGUAGE_ID: &str = "typescript";

/// The directory name is the class name.
fn class_name(dir: &Path) -> Option<String> {
    dir.file_name().and_then(|n| n.to_str()).map(str::to_owned)
}

/// Every `src/classes/<Class>/` of the project at `root` that has a `class.ts`
/// and is this language's alone (the host decides: `pulsar_class::is_owned_by`).
fn class_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = vfs::list_dir(&root.join("src").join("classes"))
        .map(|entries| {
            entries
                .into_iter()
                .map(|e| root.join("src").join("classes").join(&e.name))
                .filter(|p| vfs::is_file(&p.join(CLASS_FILE)))
                .filter(|p| pulsar_class::is_owned_by(p, LANGUAGE_ID))
                .collect()
        })
        .unwrap_or_default();
    dirs.sort();
    dirs
}

fn diagnostic(class: &str, file: &Path, message: impl Into<String>) -> CompileDiagnostic {
    CompileDiagnostic::error(Some(class.to_owned()), Some(file.to_path_buf()), message)
}

/// The project's `src`, which a class folder is in and imports stay in.
fn src_of(class_dir: &Path) -> PathBuf {
    let classes = class_dir.parent().unwrap_or(class_dir);
    classes.parent().unwrap_or(classes).to_path_buf()
}

/// `path` relative to `src`, `/`-separated.
fn relative(src: &Path, path: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = path
        .strip_prefix(src)
        .ok()?
        .components()
        .map(|c| c.as_os_str().to_str())
        .collect();
    Some(parts?.join("/"))
}

/// `src` joined with a `/`-separated path.
fn under(src: &Path, path: &str) -> PathBuf {
    path.split('/')
        .fold(src.to_path_buf(), |p, part| p.join(part))
}

/// Compile the class in `dir` from `source`, reading what it imports.
fn compile_source(
    dir: &Path,
    class: &str,
    source: &str,
    schema: Option<&ClassSchema>,
    natives: &NativeRegistry,
) -> Compiled {
    let src = src_of(dir);
    let relative = relative(&src, dir).unwrap_or_default();
    let read = |path: &str| vfs::read_to_string(&under(&src, path)).ok();
    compile_class_with(
        &ClassSource {
            class_name: class,
            file: CLASS_FILE,
            source,
            schema,
        },
        natives,
        &Sources {
            dir: &relative,
            read: &read,
        },
    )
}

/// The compiler's problems with `source` as the text of `file`, a file that
/// classes import. Nothing for a file outside `project_root`'s `src`.
pub fn check_imported_source(
    project_root: &Path,
    file: &Path,
    source: &str,
    natives: &NativeRegistry,
) -> Vec<CompileDiagnostic> {
    let src = project_root.join("src");
    let Some(path) = relative(&src, file) else {
        return Vec::new();
    };
    if !path.ends_with(".ts") || path.ends_with(".d.ts") {
        return Vec::new();
    }
    let read = |path: &str| vfs::read_to_string(&under(&src, path)).ok();
    let diagnostics = check_module(&path, source, natives, &read);
    problems_of(None, file, &src, &diagnostics)
}

/// The class's saved field identity, when it has one; `Err` is the problem of
/// an unreadable schema file.
fn read_schema(class: &str, schema_path: &Path) -> Result<Option<ClassSchema>, CompileDiagnostic> {
    match vfs::read_to_string(schema_path) {
        Ok(text) => serde_json::from_str::<ClassSchema>(&text)
            .map(Some)
            .map_err(|e| {
                diagnostic(
                    class,
                    schema_path,
                    format!("`{SCHEMA_FILE}` is not valid: {e}"),
                )
            }),
        Err(_) => Ok(None),
    }
}

/// The compiler's problems with `source` as the text of the class in `dir`:
/// nothing is read from `class.ts` or written (the editor's live check, for
/// unsaved text).
pub fn check_class_source(
    dir: &Path,
    source: &str,
    natives: &NativeRegistry,
) -> Vec<CompileDiagnostic> {
    let Some(class) = class_name(dir) else {
        return Vec::new();
    };
    let file = dir.join(CLASS_FILE);
    let previous = match read_schema(&class, &dir.join(SCHEMA_FILE)) {
        Ok(schema) => schema,
        Err(problem) => return vec![problem],
    };
    let compiled = compile_source(dir, &class, source, previous.as_ref(), natives);
    problems_of(Some(&class), &file, &src_of(dir), &compiled.diagnostics)
}

/// `file` is where a problem is, unless it names an imported file of `src`.
fn problems_of(
    class: Option<&str>,
    file: &Path,
    src: &Path,
    diagnostics: &[pulsar_script_ts::Diagnostic],
) -> Vec<CompileDiagnostic> {
    diagnostics
        .iter()
        .map(|d| CompileDiagnostic {
            severity: match d.severity {
                Severity::Error => DiagnosticSeverity::Error,
                Severity::Warning => DiagnosticSeverity::Warning,
            },
            class: class.map(str::to_owned),
            file: Some(
                d.file
                    .as_deref()
                    .map_or_else(|| file.to_path_buf(), |path| under(src, path)),
            ),
            location: d.location(),
            end_location: d.end_location(),
            message: d.message.clone(),
        })
        .collect()
}

/// Compile `dir` (a class directory). With `write`, the module, language
/// marker and updated schema are written; without, nothing is touched
/// (validation before Play). Problems are returned either way.
pub fn compile_class_dir(
    dir: &Path,
    natives: &NativeRegistry,
    write: bool,
) -> Vec<CompileDiagnostic> {
    let Some(class) = class_name(dir) else {
        return Vec::new();
    };
    let file = dir.join(CLASS_FILE);
    let Some((entry, store)) = pulsar_class::ModuleStore::for_class_dir(dir) else {
        return vec![diagnostic(&class, &file, "the class is in no project")];
    };
    let source = match vfs::read_to_string(&file) {
        Ok(source) => source,
        Err(e) => return vec![diagnostic(&class, &file, format!("failed to read: {e}"))],
    };
    let schema_path = dir.join(SCHEMA_FILE);
    let previous = match read_schema(&class, &schema_path) {
        Ok(schema) => schema,
        Err(problem) => return vec![problem],
    };

    let compiled = compile_source(dir, &class, &source, previous.as_ref(), natives);
    let src = src_of(dir);
    let mut problems = problems_of(Some(&class), &file, &src, &compiled.diagnostics);

    let Some(module) = compiled.module else {
        if write {
            // Never leave a module from an older source behind (only our
            // own: the class is ours, the host handed it to us).
            store.remove(&entry.id);
        }
        return problems;
    };
    if !write {
        return problems;
    }
    let io_error = |what: &str, path: &Path, e: String| {
        diagnostic(&class, path, format!("failed to write {what}: {e}"))
    };
    let json = match module.to_json() {
        Ok(json) => json,
        Err(e) => {
            return vec![diagnostic(
                &class,
                &file,
                format!("failed to serialise the module: {e}"),
            )]
        }
    };
    // The schema and the imported files are part of the module's source.
    let mut sources = vec![file.clone(), schema_path.clone()];
    sources.extend(compiled.imports.iter().map(|path| under(&src, path)));
    let hash = pulsar_class::modules::source_hash(&sources);
    if let Err(e) = store.write(&entry, LANGUAGE_ID, hash, json.as_bytes()) {
        problems.push(io_error("the module", store.root(), e));
        return problems;
    }
    // The schema is the class's field identity: write it when it changed.
    if let Some(schema) = compiled.schema {
        if previous.as_ref() != Some(&schema) {
            match serde_json::to_string_pretty(&schema) {
                Ok(text) => {
                    if let Err(e) = vfs::write_file(&schema_path, (text + "\n").as_bytes()) {
                        problems.push(io_error("the schema", &schema_path, e.to_string()));
                    }
                }
                Err(e) => problems.push(diagnostic(
                    &class,
                    &schema_path,
                    format!("failed to serialise the schema: {e}"),
                )),
            }
        }
    }
    tracing::info!(class = %dir.display(), "TypeScript class compiled");
    problems
}

/// Compile every TypeScript class of the project at `root` (#879): each
/// `class.ts` to its module in the project's module store,
/// linking native calls against `natives`, and refresh the generated
/// declarations. Returns every problem found.
pub fn compile_project_classes(root: &Path, natives: &NativeRegistry) -> Vec<CompileDiagnostic> {
    let dirs = class_dirs(root);
    let mut problems = Vec::new();
    for dir in &dirs {
        problems.extend(compile_class_dir(dir, natives, true));
    }
    if !dirs.is_empty() {
        write_declarations(root, natives);
    }
    problems
}

/// Check every TypeScript class without writing anything. `Err` blocks Play.
pub fn validate_project_classes(root: &Path, natives: &NativeRegistry) -> Result<(), String> {
    let errors: Vec<String> = class_dirs(root)
        .iter()
        .flat_map(|dir| compile_class_dir(dir, natives, false))
        .filter(CompileDiagnostic::is_error)
        .map(|d| d.to_string())
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "TypeScript classes have errors:\n{}",
            errors.join("\n")
        ))
    }
}

/// `Pulsar/types/pulsar.d.ts`, when it differs from what the registry says.
pub(crate) fn write_declarations(root: &Path, natives: &NativeRegistry) {
    let text = pulsar_script_ts::declarations(natives);
    let path = root.join("Pulsar").join("types").join("pulsar.d.ts");
    if vfs::read_to_string(&path).is_ok_and(|existing| existing == text) {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = vfs::create_dir_all(parent);
    }
    if let Err(e) = vfs::write_file(&path, text.as_bytes()) {
        tracing::warn!("could not write {}: {e}", path.display());
    }
}
