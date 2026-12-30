//! Classes that import functions, constants and types from other files.

use std::collections::HashMap;
use std::sync::Arc;

use pulsar_scenedb::World;
use pulsar_script_math as _;
use pulsar_script_ts::{check_module, compile_class_with, ClassSource, Compiled, Sources};
use pulsar_script_vm::{Budget, Completion, Host, Module, NativeRegistry, Program, Value, Vm};

fn registry() -> NativeRegistry {
    NativeRegistry::with_engine_natives()
}

const MATH: &str = r#"
import { STEP } from "./tuning";
export type Scores = Map<string, int>;
export function total(scores: Scores): int {
    let sum = 0;
    for (const value of scores.values()) sum += value;
    return doubled(sum) + STEP;
}
function doubled(x: int): int { return x * 2; }
"#;

const TUNING: &str = r#"
export const STEP = 5;
export const WAVES: int[] = [STEP, 10];
"#;

fn files() -> HashMap<&'static str, &'static str> {
    HashMap::from([
        ("classes/Shared/math.ts", MATH),
        ("classes/Shared/tuning.ts", TUNING),
    ])
}

fn compile(source: &str) -> Compiled {
    let files = files();
    let read = |path: &str| files.get(path).map(|text| (*text).to_owned());
    compile_class_with(
        &ClassSource {
            class_name: "Test",
            file: "class.ts",
            source,
            schema: None,
        },
        &registry(),
        &Sources {
            dir: "classes/Test",
            read: &read,
        },
    )
}

fn call(module: Module, name: &str) -> Value {
    let program = Program::link(Arc::new(module), &registry()).expect("links");
    let mut instance = program.instantiate();
    let mut world = World::new();
    let entity = world.spawn();
    let mut host = Host::at_time(&mut world, entity, 0.0);
    let func = program.entry(name).expect("exported");
    match Vm::new()
        .start(
            &program,
            &mut instance,
            func,
            &[],
            &mut host,
            &mut Budget::new(100_000),
        )
        .expect("runs")
    {
        Completion::Returned(value) => value,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_class_uses_what_its_files_export() {
    let compiled = compile(
        r#"
        import { total, Scores } from "../Shared/math";
        import { WAVES as waves, STEP } from "../Shared/tuning";
        const BONUS = STEP;
        function add(a: int, b: int): int { return a + b; }

        export default class Test {
            scores: Scores = new Map([["a", 1], ["b", 2]]);
            f(): int { return add(total(this.scores), waves[1] + waves.length + BONUS); }
        }
        "#,
    );
    assert!(
        compiled.diagnostics.is_empty(),
        "{:#?}",
        compiled.diagnostics
    );
    assert_eq!(
        compiled.imports,
        ["classes/Shared/math.ts", "classes/Shared/tuning.ts"]
    );
    assert_eq!(
        call(compiled.module.expect("a module"), "f"),
        Value::Int(11 + 10 + 2 + 5)
    );
}

#[test]
fn import_mistakes_are_reported_where_they_are() {
    for (source, needle) in [
        (
            "import { total } from \"../Shared/maths\";",
            "there is no file `src/classes/Shared/maths.ts`",
        ),
        (
            "import { totl } from \"../Shared/math\";",
            "did you mean `total`?",
        ),
        (
            "import { doubled } from \"../Shared/math\";",
            "exports no `doubled`",
        ),
        ("import total from \"../Shared/math\";", "import by name"),
        (
            "import { total } from \"lodash\";",
            "imports are not supported from packages",
        ),
        ("let shared = 1;", "must be a `const`"),
    ] {
        let compiled = compile(&format!("{source}\nexport default class Test {{}}"));
        let problems: Vec<String> = compiled
            .diagnostics
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(
            problems.iter().any(|p| p.contains(needle)),
            "{source}: {problems:?}"
        );
    }
}

#[test]
fn an_imported_file_is_checked_and_its_problems_name_it() {
    let read = |_: &str| None;
    let problems = check_module(
        "classes/Shared/bad.ts",
        "export function f(): int {\n    return this.x;\n}\n",
        &registry(),
        &read,
    );
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].file.as_deref(), Some("classes/Shared/bad.ts"));
    assert_eq!(problems[0].line, 2);
    assert!(problems[0].message.contains("has no `this`"));
}
