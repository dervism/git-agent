//! Which module may use which, and the rules that keep the terminal and the model safe,
//! checked over the source.
//!
//! The modules form layers: the command line on top, then the features, the steps they
//! share, and the core. A feature uses shared steps and the core, never another feature.
//! Shared steps use the core, and one another only as [`SHARED_EDGES`] allows. The core uses
//! only the core. No module is part of a cycle. Every `crate::` path counts, outside comments
//! and strings, in tests too.
//!
//! [`KNOWN`] lists the uses that break a rule today. It may only shrink: the test also fails
//! when one of them is gone, so that it's taken off the list.

mod rust_source;

use rust_source::{
    attributes, code_only, crate_paths, lint_names, super_run, unfollowed_paths, without_tests,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    /// `main` and `cli`, which may use anything.
    Top,
    Feature,
    /// A step several features share, named after the module it belongs to.
    Shared(&'static str),
    Core,
}

use Layer::{Core, Feature, Shared, Top};

/// Every module and its layer.
const LAYERS: &[(&str, Layer)] = &[
    ("main", Top),
    ("cli", Top),
    ("exit", Top),
    ("branch", Feature),
    ("explain", Feature),
    ("menu", Feature),
    ("split", Feature),
    ("tidy", Feature),
    ("why", Feature),
    ("staging", Shared("staging")),
    ("delivery", Shared("delivery")),
    ("secrets", Shared("secrets")),
    ("review", Shared("review")),
    ("conversation", Shared("conversation")),
    ("prompt", Shared("conversation")),
    ("api_keys", Core),
    ("config", Core),
    ("git", Core),
    ("github", Core),
    ("providers", Core),
    ("safe_text", Core),
    ("server", Core),
    ("temp", Core),
    ("test_support", Core),
    ("ui", Core),
];

/// The shared steps that may use one another, as (user, used).
const SHARED_EDGES: &[(&str, &str)] = &[
    ("staging", "review"),
    ("delivery", "review"),
    ("delivery", "secrets"),
    ("review", "conversation"),
];

/// The uses that break a rule today, as (user, used), with the step of the refactoring that
/// ends each.
const KNOWN: &[(&str, &str)] = &[
    // Step 4: each feature owns its arguments.
    ("explain", "cli"),
    ("split", "cli"),
    // Step 5: why's parsers of git's output move to `git/blame.rs`, and git's tests build their
    // line ranges themselves instead of with `why::Target` and `why::head_line`.
    ("git", "why"),
];

/// Lints that, allowed or expected, would let text reach the terminal past `ui`'s gate, or
/// hide a print.
const GATE_LINTS: [&str; 10] = [
    "clippy::disallowed_methods",
    "clippy::disallowed_method",
    "renamed_and_removed_lints",
    "clippy::print_stdout",
    "clippy::print_stderr",
    "clippy::dbg_macro",
    "clippy::all",
    "clippy::style",
    "clippy::restriction",
    "warnings",
];

/// The module that does the checking. Its own tests hold paths in strings, and it may read
/// everything, so it's the one module the rules leave out.
const CHECKER: &str = "layers";

/// A source file: its text, its code without comments or the insides of strings, and that
/// code without its test items.
struct Source {
    module: String,
    path: PathBuf,
    /// Its path below `src/`, such as `split/command.rs`.
    file: String,
    /// Folders between `src/` and the file's module: 0 for `src/git.rs` and `src/server/mod.rs`.
    depth: usize,
    raw: String,
    code: String,
    /// The code outside tests: none in a test module's own file.
    outside_tests: String,
    /// The test modules it declares in files of their own, as `main` declares this one.
    test_modules: Vec<String>,
}

/// Every source file but the checker's. A test module's own file counts, all of it as tests.
fn sources() -> Vec<Source> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let all: Vec<Source> = rust_files(&src)
        .into_iter()
        .map(|path| read(&src, path))
        .filter(|source| source.module != CHECKER)
        .collect();
    let test_files: Vec<PathBuf> = all.iter().flat_map(test_module_paths).collect();
    all.into_iter()
        .map(|source| {
            if test_files.iter().any(|test| source.path.starts_with(test)) {
                Source {
                    outside_tests: String::new(),
                    ..source
                }
            } else {
                source
            }
        })
        .collect()
}

fn read(src: &Path, path: PathBuf) -> Source {
    let raw = fs::read_to_string(&path).unwrap();
    let code = code_only(&raw);
    let without = without_tests(&code);
    let relative = path.strip_prefix(src).unwrap();
    let name = relative
        .components()
        .next()
        .unwrap()
        .as_os_str()
        .to_string_lossy();
    let depth = relative.components().count() - 1 - usize::from(path.ends_with("mod.rs"));
    Source {
        module: name.strip_suffix(".rs").unwrap_or(&name).to_owned(),
        file: relative.to_string_lossy().into_owned(),
        depth,
        raw,
        code,
        outside_tests: without.code,
        test_modules: without.test_modules,
        path,
    }
}

/// The files of the test modules `source` declares with `#[cfg(test)] mod name;`: `name.rs`
/// and the folder `name`, next to where its own submodules live.
fn test_module_paths(source: &Source) -> Vec<PathBuf> {
    let declaring = &source.path;
    let folder = if declaring.ends_with("main.rs") || declaring.ends_with("mod.rs") {
        declaring.parent().unwrap().to_path_buf()
    } else {
        declaring.with_extension("")
    };
    source
        .test_modules
        .iter()
        .flat_map(|name| [folder.join(format!("{name}.rs")), folder.join(name)])
        .collect()
}

fn rust_files(folder: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(folder)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .flat_map(|path| {
            if path.is_dir() {
                rust_files(&path)
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                vec![path]
            } else {
                Vec::new()
            }
        })
        .collect();
    files.sort();
    files
}

fn layer_of(module: &str) -> Layer {
    LAYERS
        .iter()
        .find(|(name, _)| *name == module)
        .map(|(_, layer)| *layer)
        .unwrap_or_else(|| panic!("module {module} has no layer in LAYERS"))
}

fn may_use(user: Layer, used: Layer) -> bool {
    match (user, used) {
        (Top, _) => true,
        (_, Top | Feature) => false,
        (Shared(user), Shared(used)) => user == used || SHARED_EDGES.contains(&(user, used)),
        (Core, Shared(_)) => false,
        (Feature | Shared(_), _) | (Core, Core) => true,
    }
}

type Uses = BTreeSet<(String, String)>;

/// Every use of one module by another, as (user, used). A path to something that isn't a
/// module is to an item of the crate's root, `main`.
fn uses(sources: &[Source]) -> Uses {
    let modules: BTreeSet<&str> = LAYERS.iter().map(|(name, _)| *name).collect();
    sources
        .iter()
        .flat_map(|source| {
            crate_paths(&source.code).into_iter().map(|name| {
                let used = if modules.contains(name.as_str()) {
                    name
                } else {
                    "main".to_owned()
                };
                (source.module.clone(), used)
            })
        })
        .filter(|(user, used)| user != used)
        .collect()
}

fn known() -> Uses {
    KNOWN
        .iter()
        .map(|(user, used)| ((*user).to_owned(), (*used).to_owned()))
        .collect()
}

/// A cycle among `edges`, as the modules on it, if there's one.
fn cycle(edges: &Uses) -> Option<Vec<String>> {
    let mut graph: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (user, used) in edges {
        graph.entry(user).or_default().push(used);
    }
    let mut done = BTreeSet::new();
    graph
        .keys()
        .find_map(|start| path_back(&graph, start, &mut vec![*start], &mut done))
}

/// A path from the last module of `path` back to one already on it.
fn path_back<'a>(
    graph: &BTreeMap<&'a str, Vec<&'a str>>,
    module: &'a str,
    path: &mut Vec<&'a str>,
    done: &mut BTreeSet<&'a str>,
) -> Option<Vec<String>> {
    if done.contains(module) {
        return None;
    }
    for &next in graph.get(module).into_iter().flatten() {
        if let Some(start) = path.iter().position(|&on| on == next) {
            return Some(path[start..].iter().map(ToString::to_string).collect());
        }
        path.push(next);
        let found = path_back(graph, next, path, done);
        path.pop();
        if found.is_some() {
            return found;
        }
    }
    done.insert(module);
    None
}

/// The modules whose code outside tests holds `text`, with how often.
fn occurrences(sources: &[Source], text: &str) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for source in sources {
        let count = source.outside_tests.matches(text).count();
        if count > 0 {
            *found.entry(source.module.clone()).or_default() += count;
        }
    }
    found
}

/// The modules whose code outside tests uses `name`, such as `.complete` or `::complete`,
/// as a whole word, with how often: `.complete(` counts, `.complete_plan(` doesn't.
fn calls(sources: &[Source], name: &str) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for source in sources {
        let code = &source.outside_tests;
        let count = code
            .match_indices(name)
            .filter(|(index, _)| {
                let after = code[index + name.len()..].chars().next();
                !after.is_some_and(|character| character.is_alphanumeric() || character == '_')
            })
            .count();
        if count > 0 {
            *found.entry(source.module.clone()).or_default() += count;
        }
    }
    found
}

/// The files, below `src/`, whose code outside tests holds one of `texts`.
fn files_with(sources: &[Source], texts: &[&str]) -> BTreeSet<String> {
    sources
        .iter()
        .filter(|source| texts.iter().any(|text| source.outside_tests.contains(text)))
        .map(|source| source.file.clone())
        .collect()
}

/// The source of `file`, below `src/`.
fn source_of<'a>(sources: &'a [Source], file: &str) -> &'a Source {
    let found = sources.iter().find(|source| source.file == file);
    found.unwrap_or_else(|| panic!("{file} is gone"))
}

/// The files, below `src/`, whose code outside tests names one of `names` as a word.
fn files_naming(sources: &[Source], names: &[&str]) -> BTreeSet<String> {
    sources
        .iter()
        .filter(|source| words(&source.outside_tests).any(|word| names.contains(&word)))
        .map(|source| source.file.clone())
        .collect()
}

/// The identifiers in `code`, in order.
fn words(code: &str) -> impl Iterator<Item = &str> {
    code.split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .filter(|word| !word.is_empty())
}

fn modules_with(sources: &[Source], texts: &[&str]) -> BTreeSet<String> {
    texts
        .iter()
        .flat_map(|text| occurrences(sources, text).into_keys())
        .collect()
}

/// The lints among `lints` that code outside tests allows or expects, by module.
fn quieted(sources: &[Source], lints: &[&str]) -> Vec<(String, String)> {
    sources
        .iter()
        .flat_map(|source| {
            attributes(&source.outside_tests)
                .into_iter()
                .flat_map(|attribute| {
                    let mut names = lint_names(attribute.text, "allow");
                    names.extend(lint_names(attribute.text, "expect"));
                    names
                })
                .filter(|name| lints.contains(&name.as_str()))
                .map(|name| (source.module.clone(), name))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(ToString::to_string).collect()
}

mod tests {
    use super::*;

    #[test]
    fn every_module_has_a_layer() {
        let found: BTreeSet<String> = sources()
            .iter()
            .map(|source| source.module.clone())
            .collect();
        let listed = set(&LAYERS.iter().map(|(name, _)| *name).collect::<Vec<_>>());
        assert_eq!(
            found, listed,
            "LAYERS must name every module, and only those"
        );
    }

    #[test]
    fn every_use_follows_the_layers_or_is_known() {
        let broken: Uses = uses(&sources())
            .into_iter()
            .filter(|(user, used)| !may_use(layer_of(user), layer_of(used)))
            .collect();
        let known = known();
        let new: Vec<_> = broken.difference(&known).collect();
        let gone: Vec<_> = known.difference(&broken).collect();
        assert!(
            new.is_empty() && gone.is_empty(),
            "uses that break a rule and aren't in KNOWN: {new:?}; uses in KNOWN that are gone, \
             so take them off: {gone:?}"
        );
    }

    #[test]
    fn no_module_is_part_of_a_cycle_but_through_known_uses() {
        let known = known();
        let below_the_top: Uses = uses(&sources())
            .into_iter()
            .filter(|(user, _)| layer_of(user) != Top)
            .filter(|use_| !known.contains(use_))
            .collect();
        assert_eq!(cycle(&below_the_top), None);
    }

    #[test]
    fn the_reader_follows_every_path() {
        for source in sources() {
            let mut unfollowed = unfollowed_paths(&source.raw, &source.code);
            // A test module inside a file adds a level, which its own `super::` climbs back.
            let in_tests = source.depth + usize::from(!source.outside_tests.is_empty());
            if super_run(&source.outside_tests) > source.depth || super_run(&source.code) > in_tests
            {
                unfollowed.push("super:: above the module".to_owned());
            }
            assert!(
                unfollowed.is_empty(),
                "{}: {unfollowed:?}",
                source.path.display()
            );
        }
    }

    /// Only `ui/gate.rs` takes stdout and stderr, in two functions that return them behind a
    /// `Gate`, which writes only `Shown` text. Only `ui/styled.rs` makes a `Shown`, from text it
    /// escaped. Both files keep their fields private and declare no module, so no other code can
    /// reach a gate's stream or make a `Shown` of its own.
    #[test]
    fn only_the_gate_takes_the_terminal_and_it_writes_only_shown_text() {
        let sources = sources();
        let gate = ("ui".to_owned(), "clippy::disallowed_methods".to_owned());
        assert_eq!(quieted(&sources, &GATE_LINTS), [gate.clone(), gate]);
        let file = |name: &str| source_of(&sources, name).outside_tests.as_str();
        let code = file("ui/gate.rs");
        let gate_lint = "clippy::disallowed_methods".to_owned();
        let allowed: Vec<&str> = attributes(code)
            .into_iter()
            .filter(|attribute| lint_names(attribute.text, "allow").contains(&gate_lint))
            .map(|attribute| code[attribute.end..].trim_start())
            .collect();
        let handles = [
            "pub(super) fn stdout() -> Gate<io::Stdout> {\n    Gate(io::stdout())\n}",
            "pub(super) fn stderr() -> Gate<io::Stderr> {\n    Gate(io::stderr())\n}",
        ];
        assert_eq!(allowed.len(), handles.len());
        for (code, handle) in allowed.iter().zip(handles) {
            let start: String = code.chars().take(80).collect();
            assert!(code.starts_with(handle), "{handle:?} in {start:?}");
        }
        for (name, private) in [
            ("ui/gate.rs", "pub(super) struct Gate<W>(W);"),
            ("ui/styled.rs", "pub(super) struct Shown(String);"),
        ] {
            assert!(file(name).contains(private), "{name} without {private:?}");
            assert!(
                !words(file(name)).any(|word| word == "mod"),
                "{name} declares a module"
            );
        }
    }

    #[test]
    fn main_warns_about_printing_and_debugging() {
        let sources = sources();
        let main = sources
            .iter()
            .find(|source| source.module == "main")
            .unwrap();
        // Only an attribute that is the level itself counts: inside a `cfg_attr`, it wouldn't
        // hold for the build that ships.
        let warned: BTreeSet<String> = attributes(&main.outside_tests)
            .into_iter()
            .filter(|attribute| attribute.inner)
            .flat_map(|attribute| {
                ["warn", "deny", "forbid"]
                    .into_iter()
                    .filter(|level| {
                        attribute
                            .text
                            .trim_start()
                            .starts_with(&format!("{level}("))
                    })
                    .flat_map(|level| lint_names(attribute.text, level))
                    .collect::<Vec<_>>()
            })
            .collect();
        for lint in [
            "clippy::print_stdout",
            "clippy::print_stderr",
            "clippy::dbg_macro",
        ] {
            assert!(warned.contains(lint), "main must warn about {lint}");
        }
    }

    /// Without `unsafe`, no code can make a handle from a file descriptor's number, which the
    /// checks of the gate and of the devices rely on.
    #[test]
    fn the_crate_forbids_unsafe_code() {
        let sources = sources();
        let main = sources
            .iter()
            .find(|source| source.module == "main")
            .unwrap();
        let forbidden: Vec<String> = attributes(&main.outside_tests)
            .into_iter()
            .filter(|attribute| {
                attribute.inner && attribute.text.trim_start().starts_with("forbid(")
            })
            .flat_map(|attribute| lint_names(attribute.text, "forbid"))
            .collect();
        assert!(
            forbidden.contains(&"unsafe_code".to_owned()),
            "{forbidden:?}"
        );
    }

    /// The macros `code` invokes by a bare name, such as `writeln` for `writeln!(…)`, which a
    /// macro of that name defined elsewhere could take the place of. A path that starts with
    /// `::std::`, as in `::std::writeln!(…)`, names the standard library's, which nothing can. It
    /// reads `name!` as rustfmt writes it, with nothing between the name and the `!`.
    fn bare_macros(code: &str) -> BTreeSet<String> {
        code.match_indices('!')
            .filter(|&(index, _)| code[index + 1..].trim_start().starts_with(['(', '[', '{']))
            .filter_map(|(index, _)| {
                let before = &code[..index];
                let start = before
                    .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .map_or(0, |found| found + 1);
                let name = &before[start..];
                let path = before[..start].strip_suffix("::std::");
                let named_by_std = path.is_some_and(|path| {
                    !path
                        .trim_end()
                        .ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == ':')
                });
                (!name.is_empty() && !named_by_std).then(|| name.to_owned())
            })
            .collect()
    }

    #[test]
    fn finds_the_macros_invoked_by_a_bare_name() {
        let code = "fn a() { write!(x, y); ::std::writeln!(x); if !(b) {} }\n\
                    fn c() -> bool { d != e && vec![1].is_empty() && ::std::vec![2].is_empty() }\n\
                    #![forbid(x)]";
        assert_eq!(bare_macros(code), set(&["vec", "write"]));
        let not_std = "a::std::print!(x); crate::std::dbg!(x); self::std::assert!(x); \
                       super::std::panic!(x); std::format!(x); ::core::todo!(x); (::std::matches!(x)); \
                       a ::std::eprint!(x); b\n::std::unreachable!(x); = ::std::concat!(x)";
        let bare = [
            "assert",
            "dbg",
            "eprint",
            "format",
            "panic",
            "print",
            "todo",
            "unreachable",
        ];
        assert_eq!(bare_macros(not_std), set(&bare));
    }

    /// FNV-1a of `text`, a hash that stays the same from one Rust release to the next.
    fn fnv1a(text: &str) -> u64 {
        text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    /// `pin` as `REVIEWED` writes it, such as `0x127b_e1e0_7cd8_38e3`.
    fn pin_literal(pin: u64) -> String {
        let hex = format!("{pin:016x}");
        let groups: Vec<&str> = (0..4).map(|group| &hex[group * 4..group * 4 + 4]).collect();
        format!("0x{}", groups.join("_"))
    }

    #[test]
    fn pins_text_by_fnv_1a() {
        assert_eq!(fnv1a(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a("a"), 0xaf63_dc4c_8601_ec8c);
        assert_ne!(fnv1a("ab"), fnv1a("ba"));
        assert_eq!(pin_literal(0xaf63_dc4c_8601_ec8c), "0xaf63_dc4c_8601_ec8c");
        assert_eq!(pin_literal(1), "0x0000_0000_0000_0001");
    }

    /// The files that what git-agent writes through `ui` rests on, each pinned by [`fnv1a`] as
    /// a security review approved it, on the date given.
    const REVIEWED: [(&str, u64, &str); 4] = [
        ("safe_text.rs", 0x7bd5_ec79_b78c_9a1d, "2026-11-15"),
        ("ui/ask.rs", 0xa320_6304_3bb6_b176, "2026-11-15"),
        ("ui/gate.rs", 0x127b_e1e0_7cd8_38e3, "2026-11-14"),
        ("ui/styled.rs", 0xaf77_a4a5_016e_4c57, "2026-11-14"),
    ];

    /// What git-agent writes through `ui`'s gate rests on the escaping in `safe_text.rs`, the
    /// pieces in `ui/styled.rs` and the gate in `ui/gate.rs`, and `ui/ask.rs` draws its prompts
    /// past the gate. A text check can't tell what code does, so this pins the four files as a
    /// security review approved them. It is a tripwire, not a lock: a change to one fails here
    /// until it has been reviewed and its new pin set, with the date, in the same change. The
    /// failure doesn't print the new pin, so that nobody sets it without that review.
    #[test]
    fn the_files_the_terminal_rests_on_are_as_reviewed() {
        let sources = sources();
        let changed: Vec<String> = REVIEWED
            .iter()
            .filter(|&&(file, pin, _)| fnv1a(&source_of(&sources, file).raw) != pin)
            .map(|&(file, pin, date)| {
                let old = pin_literal(pin);
                format!(
                    "  {file}, reviewed {date} as {old}: `git log -S{old} -- {}` names the \
                     commit that set that pin, and `git diff <it> -- src/{file}` shows what \
                     changed",
                    file!()
                )
            })
            .collect();
        assert!(
            changed.is_empty(),
            "changed since their security review:\n{}\nOnce a security review has approved the \
             change, it runs `cargo test shows_the_current_pins -- --ignored` for the new pins and \
             sets them, with the date, in `REVIEWED`.",
            changed.join("\n")
        );
    }

    /// Run by hand, it fails with the current pins of the files in `REVIEWED`, for a security
    /// review that has approved them to set.
    #[test]
    #[ignore = "it shows the current pins, for a security review to set"]
    fn shows_the_current_pins() {
        let sources = sources();
        let pins: Vec<String> = REVIEWED
            .iter()
            .map(|&(file, _, _)| {
                let pin = pin_literal(fnv1a(&source_of(&sources, file).raw));
                format!("  (\"{file}\", {pin}, \"<the date of the review>\"),")
            })
            .collect();
        panic!("the current pins:\n{}", pins.join("\n"));
    }

    /// The pinned files invoke macros by their `::std::` path, so that no macro defined
    /// elsewhere takes their place, and no module defines or imports macros of its own.
    #[test]
    fn the_reviewed_files_name_their_macros_by_their_std_path() {
        let sources = sources();
        for (file, _, _) in REVIEWED {
            let bare = bare_macros(&source_of(&sources, file).outside_tests);
            assert!(bare.is_empty(), "{file} invokes {bare:?} by a bare name");
        }
        let defining = files_naming(&sources, &["macro_rules", "macro_use"]);
        assert!(defining.is_empty(), "{defining:?}");
    }

    /// The parent files that may declare the module of `file`, and the module's name: `main.rs`
    /// and `git` for `git.rs`, and `git.rs` or `git/mod.rs` and `names` for `git/names.rs`.
    fn declared_by(file: &str) -> (Vec<String>, String) {
        let path = Path::new(file);
        let (folder, name) = if path.ends_with("mod.rs") {
            let module = path.parent().unwrap();
            (module.parent().unwrap(), module.file_name().unwrap())
        } else {
            (path.parent().unwrap(), path.file_stem().unwrap())
        };
        let parents = match folder.to_str().unwrap() {
            "" => vec!["main.rs".to_owned()],
            folder => vec![format!("{folder}.rs"), format!("{folder}/mod.rs")],
        };
        (parents, name.to_string_lossy().into_owned())
    }

    /// Whether `code` declares the module `name` out of line, at its top level and not inside
    /// another module or a macro call: `mod name;`, with or without `pub`.
    fn declares(code: &str, name: &str) -> bool {
        let declaration = format!("mod {name};");
        code.match_indices(&declaration).any(|(index, _)| {
            let before = &code[..index];
            let balanced = |open: char, close: char| {
                before.matches(open).count() == before.matches(close).count()
            };
            let at_top = balanced('{', '}') && balanced('(', ')') && balanced('[', ']');
            at_top && (index == 0 || before.ends_with(|c: char| c.is_whitespace() || c == ')'))
        })
    }

    /// The module `item` declares out of line, such as `ask` for `pub mod ask;`, if it is one.
    fn declared_module(item: &str) -> Option<&str> {
        let end = item.find(['{', ';'])?;
        let words: Vec<&str> = item[..end].split_whitespace().collect();
        match (item[end..].starts_with(';'), words.as_slice()) {
            (true, [.., "mod", name]) => Some(name),
            _ => None,
        }
    }

    /// What follows `end` in `code`, past the attributes after it: the item they apply to.
    fn item_after<'a>(code: &'a str, all: &[rust_source::Attribute<'_>], end: usize) -> &'a str {
        let rest = code[end..].trim_start();
        let at = code.len() - rest.len();
        match all.iter().find(|next| next.start == at) {
            Some(next) => item_after(code, all, next.end),
            None => rest,
        }
    }

    /// Each attribute of an out-of-line module declaration in `code`, with the module's name,
    /// such as `tests` and `cfg(test)` for `#[cfg(test)] mod tests;`. An inner attribute,
    /// `#![…]`, applies to the module it is in.
    fn declaration_attributes(code: &str) -> Vec<(String, String)> {
        let mut all = attributes(code);
        all.retain(|attribute| !attribute.inner);
        all.iter()
            .filter_map(|attribute| {
                let name = declared_module(item_after(code, &all, attribute.end))?;
                let text = attribute
                    .text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                Some((name.to_owned(), text))
            })
            .collect()
    }

    #[test]
    fn finds_the_parents_that_may_declare_a_file() {
        let declared = |parents: &[&str], name: &str| {
            let parents = parents.iter().map(|&parent| parent.to_owned()).collect();
            (parents, name.to_owned())
        };
        assert_eq!(declared_by("git.rs"), declared(&["main.rs"], "git"));
        let server = declared(&["main.rs"], "server");
        assert_eq!(declared_by("server/mod.rs"), server);
        let names = declared(&["git.rs", "git/mod.rs"], "names");
        assert_eq!(declared_by("git/names.rs"), names);
        let deep = declared(&["secrets/redact.rs", "secrets/redact/mod.rs"], "diff_scan");
        assert_eq!(declared_by("secrets/redact/diff_scan.rs"), deep);
    }

    #[test]
    fn finds_modules_declared_out_of_line() {
        let code = "mod a;\npub mod b;\npub(crate) mod c;\nmod d {}\nfn amod e;\n\
                    #[cfg(any())]\nmod f {\n    mod g;\n}\nx! { mod h; }\nx!( mod i; )\nx![ mod j; ]";
        let found: Vec<bool> = ["a", "b", "c", "d", "e", "g", "h", "i", "j"]
            .iter()
            .map(|name| declares(code, name))
            .collect();
        assert_eq!(
            found,
            [true, true, true, false, false, false, false, false, false]
        );
        for (item, declared) in [
            ("mod a;", Some("a")),
            ("pub(in crate::x) mod a;\nfn f() {}", Some("a")),
            ("mod a {}", None),
            ("mod a", None),
            ("struct D;", None),
            ("use x::mod_y;", None),
        ] {
            assert_eq!(declared_module(item), declared, "{item:?}");
        }
    }

    #[test]
    fn finds_the_attributes_of_module_declarations() {
        let code = "#![forbid(x)]\nmod z;\n#[cfg(test)]\nmod a;\n#[allow(x)]\n#[cfg(test)]\npub mod b;\n\
                    #[cfg(test)]\nmod c {}\n#[derive(X)]\nstruct D;\n#[path = \"\"]\nmod e;\n\
                    #[cfg(\n test\n)]\nmod f;";
        let found = declaration_attributes(&code_only(code));
        let found: Vec<(&str, &str)> = found
            .iter()
            .map(|(name, text)| (name.as_str(), text.as_str()))
            .collect();
        let expected = [
            ("a", "cfg(test)"),
            ("b", "allow(x)"),
            ("b", "cfg(test)"),
            ("e", "path = \"\""),
            ("f", "cfg( test )"),
        ];
        assert_eq!(found, expected);
    }

    /// The modules declared only for tests, which the shipped program doesn't have.
    const TEST_MODULES: [&str; 2] = ["layers", "test_support"];

    /// The layer tests read each module from its file, so each file must be the module that
    /// compiles: declared by a plain `mod name;` in its parent, which has no inline module of
    /// that name. The compiler's own list of what it read for the tests checks the same from the
    /// other side.
    #[test]
    fn each_file_is_the_module_its_parent_declares() {
        let sources = sources();
        let code_of = |file: &String| {
            let found = sources.iter().find(|source| &source.file == file);
            found.map(|source| source.code.as_str())
        };
        for source in sources.iter().filter(|source| source.file != "main.rs") {
            let (parents, name) = declared_by(&source.file);
            let parent = parents.iter().find_map(code_of);
            let parent = parent.unwrap_or_else(|| panic!("no parent file for {}", source.file));
            assert!(
                declares(parent, &name),
                "{}: no `mod {name};` in its parent",
                source.file
            );
            let inline = format!("mod {name} {{");
            assert!(
                !parent.contains(&inline),
                "{}: its parent has `{inline}`",
                source.file
            );
        }
    }

    /// No code compiles from elsewhere than its file: no `include!`, `cfg_select!` or `cfg_match!`,
    /// no `include_str!` or `include_bytes!` but of the config's fixtures, no `#[path]`, no module with
    /// a raw `r#` name, and no attribute on a `mod name;` but `#[cfg(test)]`, and that only for
    /// the modules only tests have. No `rustfmt` attribute or config either, so that
    /// `cargo fmt --check` keeps the code in the forms these checks read, but for what rustfmt
    /// leaves as written: the body of a macro it can't parse, and a statement too long for a line.
    #[test]
    fn no_code_compiles_from_elsewhere_than_its_file() {
        let sources = sources();
        let including: BTreeSet<String> = sources
            .iter()
            .filter(|source| {
                words(&source.code).any(|word| ["include_str", "include_bytes"].contains(&word))
            })
            .map(|source| source.file.clone())
            .collect();
        assert_eq!(including, set(&["config/file.rs", "menu/answer.rs"]));
        for source in sources {
            let file = &source.file;
            assert!(
                !source.code.contains("mod r#"),
                "{file}: a module with a raw name"
            );
            let refused = ["include", "cfg_select", "cfg_match"];
            let named = words(&source.code).find(|word| refused.contains(word));
            assert!(
                named.is_none(),
                "{file}: {named:?} compiles code the checks can't follow"
            );
            for attribute in attributes(&source.code) {
                let named =
                    words(attribute.text).any(|word| word == "path" || word.starts_with("rustfmt"));
                assert!(!named, "{file}: #[{}]", attribute.text);
            }
            for (name, text) in declaration_attributes(&source.code) {
                let test_only = text == "cfg(test)" && TEST_MODULES.contains(&name.as_str());
                assert!(test_only, "{file}: #[{text}] on `mod {name};`");
            }
        }
    }

    /// The files the compiler read for this test binary, from the list cargo keeps beside it.
    fn compiled_files() -> BTreeSet<String> {
        let dep_info = std::env::current_exe().unwrap().with_extension("d");
        let text = fs::read_to_string(&dep_info).unwrap_or_else(|err| {
            panic!(
                "can't read {}, what the compiler read: {err}",
                dep_info.display()
            )
        });
        dep_info_files(&text, Path::new(env!("CARGO_MANIFEST_DIR")))
    }

    /// The files a dep-info file lists, one on each line that ends in `:`, relative to `root`
    /// and without `..`.
    fn dep_info_files(text: &str, root: &Path) -> BTreeSet<String> {
        text.lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.strip_suffix(':'))
            .map(|file| {
                let path = Path::new(file);
                without_dots(path.strip_prefix(root).unwrap_or(path))
            })
            .collect()
    }

    /// `path` with each `..` taking away the name before it, and `.` left out, joined by `/`. A
    /// `..` with no name before it stays, and so does the root, so a path out of the folder
    /// doesn't look like one in it.
    fn without_dots(path: &Path) -> String {
        use std::path::Component;
        let parts = path.components().fold(Vec::new(), |mut parts, component| {
            match component {
                Component::CurDir => {}
                Component::ParentDir if matches!(parts.last(), Some(Component::Normal(_))) => {
                    parts.pop();
                }
                component => parts.push(component),
            }
            parts
        });
        let named = parts.iter().map(|part| match part {
            Component::RootDir => String::new(),
            part => part.as_os_str().to_string_lossy().into_owned(),
        });
        named.collect::<Vec<_>>().join("/")
    }

    #[test]
    fn reads_the_files_a_dep_info_file_lists() {
        let text = "/t/deps/x.d: src/main.rs src/a.rs\n/t/deps/x: src/main.rs src/a.rs\n\n\
                    src/main.rs:\n/root/src/a.rs:\nsrc/menu/../config/f.toml:\n\
                    src/../../src/ui/gate.rs:\n./src/b.rs:\n/../src/c.rs:\n/else/src/d.rs:\n\
                    # env-dep:X=1\n";
        let files = [
            "../src/ui/gate.rs",
            "/../src/c.rs",
            "/else/src/d.rs",
            "src/a.rs",
            "src/b.rs",
            "src/config/f.toml",
            "src/main.rs",
        ];
        assert_eq!(dep_info_files(text, Path::new("/root")), set(&files));
    }

    /// The checks here read the `.rs` files below `src/`, so those must be all the code the
    /// compiler builds for the tests, and every one of them, besides the fixtures that the
    /// config's tests read as text, right in `src/config/fixtures/`. It reads the test build's
    /// list only: what only the shipped build compiles is beyond it.
    #[test]
    fn the_compiler_reads_the_files_the_checks_read() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let read: BTreeSet<String> = rust_files(&root.join("src"))
            .iter()
            .map(|path| without_dots(path.strip_prefix(root).unwrap()))
            .collect();
        let (code, text): (BTreeSet<String>, BTreeSet<String>) = compiled_files()
            .into_iter()
            .partition(|file| file.ends_with(".rs"));
        let unread: Vec<&String> = code.difference(&read).collect();
        let uncompiled: Vec<&String> = read.difference(&code).collect();
        assert!(
            unread.is_empty() && uncompiled.is_empty(),
            "compiled, but not read by these checks: {unread:?}; read, but not compiled: \
             {uncompiled:?}"
        );
        let fixture = |file: &&String| {
            let name = file.strip_prefix("src/config/fixtures/");
            name.is_some_and(|name| !name.contains('/') && name.ends_with(".toml"))
        };
        let other: Vec<&String> = text.iter().filter(|file| !fixture(file)).collect();
        assert!(other.is_empty(), "the compiler read {other:?}");
    }

    /// clap prints its help, version and errors past `ui`'s gate, so only `cli` may use it, and
    /// no code outside tests gets a clap error from it.
    #[test]
    fn only_cli_uses_clap() {
        let sources = sources();
        assert_eq!(files_naming(&sources, &["clap"]), set(&["cli.rs"]));
        let parsing = files_naming(&sources, &["try_parse_from"]);
        assert_eq!(parsing, set(&["cli.rs"]));
    }

    /// The files that open files for writing, a short list to read when a change could write to
    /// the terminal through a path it finds at run time, such as `SSH_TTY`'s. It matches the
    /// paths as written, so an import of a bare `write`, or a renamed or grouped one, such as
    /// `use std::fs::File as F` or `use std::fs::{self, write}`, gets past it.
    #[test]
    fn only_some_files_open_files_for_writing() {
        let opening = [
            "OpenOptions",
            "File::create",
            "File::options",
            "fs::write",
            "fs::copy",
        ];
        let expected = [
            "config/write.rs",
            "git/blame.rs",
            "git/commit.rs",
            "git/published.rs",
            "git/rewrite.rs",
            "main.rs",
            "menu.rs",
            "review/editor.rs",
            "split/command.rs",
            "staging/untracked.rs",
        ];
        assert_eq!(files_with(&sources(), &opening), set(&expected));
    }

    /// Only the gate handles file descriptors, so no other code can write to the terminal through
    /// one, such as stdin's, which is often the terminal opened for writing too.
    #[test]
    fn only_the_gate_handles_file_descriptors() {
        let handles = [
            "AsFd",
            "AsRawFd",
            "BorrowedFd",
            "FromRawFd",
            "IntoRawFd",
            "OwnedFd",
            "as_fd",
            "as_raw_fd",
            "from_raw_fd",
            "into_raw_fd",
            "try_clone_to_owned",
        ];
        assert_eq!(files_naming(&sources(), &handles), set(&["ui/gate.rs"]));
    }

    /// The names `code` takes from `ui`: `Styled` for `ui::Styled`, `bold` and `dim` for
    /// `ui::{bold, dim}`, and `*` for `ui::*`, which takes everything.
    fn taken_from_ui(code: &str) -> BTreeSet<String> {
        code.match_indices("ui::")
            .filter(|&(index, _)| {
                !code[..index].ends_with(|c: char| c.is_alphanumeric() || c == '_')
            })
            .flat_map(|(index, path)| {
                let rest = code[index + path.len()..].trim_start();
                match rest.strip_prefix('{') {
                    Some(group) => group[..group.find('}').unwrap_or(group.len())]
                        .split(',')
                        .map(str::trim)
                        .collect(),
                    None => vec![rest],
                }
            })
            .map(|path| {
                let end = path
                    .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .unwrap_or(path.len());
                let name = if end == 0 {
                    path.get(..1).unwrap_or("")
                } else {
                    &path[..end]
                };
                name.to_owned()
            })
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// Whether `code` imports `ui` under another name, as `use crate::ui as screen;` does, which
    /// [`taken_from_ui`] can't follow.
    fn renames_ui(code: &str) -> bool {
        let words: Vec<&str> = words(code).collect();
        words.windows(2).any(|pair| pair == ["ui", "as"])
    }

    /// The paths are as rustfmt writes them, which `cargo fmt --check` keeps, but for the body of
    /// a macro it can't parse and a statement too long for a line.
    #[test]
    fn finds_the_names_taken_from_ui() {
        let code = "use crate::ui::{Styled, dim,};\nui::info(x);\ngui::y();\nuse crate::ui::*;";
        assert_eq!(taken_from_ui(code), set(&["*", "Styled", "dim", "info"]));
        assert_eq!(
            taken_from_ui("use crate::ui;\nlet s: ui::Styled;"),
            set(&["Styled"])
        );
        assert_eq!(
            taken_from_ui("use crate::ui::{self as screen};"),
            set(&["self"])
        );
        for renamed in [
            "use crate::ui as screen;",
            "use crate::{git, ui as screen};",
        ] {
            assert!(renames_ui(renamed), "{renamed}");
        }
        for kept in [
            "use crate::ui;",
            "use crate::gui as screen;",
            "let ui = 1; ui_as(x);",
        ] {
            assert!(!renames_ui(kept), "{kept}");
        }
    }

    /// A review tells the person everything through the `Person` port, where a test can hear it.
    /// From `ui` it takes only the text it tells, `Styled` and the functions that make it, and
    /// `OutputClosed`, which the port fails with. The terminal's own adapter takes the rest.
    #[test]
    fn the_reviews_take_only_styled_text_from_ui() {
        let allowed = set(&[
            "OutputClosed",
            "Styled",
            "bold",
            "dim",
            "green",
            "plain",
            "question",
            "red",
            "yellow",
        ]);
        let reviews: Vec<Source> = sources()
            .into_iter()
            .filter(|source| source.module == "review" && source.file != "review/terminal.rs")
            .collect();
        assert!(
            reviews
                .iter()
                .any(|source| source.file == "review/revise.rs")
        );
        for source in reviews {
            assert!(
                !renames_ui(&source.outside_tests),
                "{} renames ui",
                source.file
            );
            let taken = taken_from_ui(&source.outside_tests);
            let others: Vec<&String> = taken.difference(&allowed).collect();
            assert!(
                others.is_empty(),
                "{} takes {others:?} from ui",
                source.file
            );
        }
    }

    /// `inquire` draws past `ui`'s gate, so only `ui`'s prompts, which take labels from
    /// `safe_text`, may use it: no other code names it at all.
    #[test]
    fn only_ui_draws_with_inquire() {
        assert_eq!(files_naming(&sources(), &["inquire"]), set(&["ui/ask.rs"]));
    }

    #[test]
    fn one_place_sends_to_the_model() {
        let sources = sources();
        let mut sends = calls(&sources, ".complete");
        sends.remove("server");
        assert_eq!(sends, BTreeMap::from([("conversation".to_owned(), 1)]));
        let mut by_path = calls(&sources, "::complete");
        by_path.remove("server");
        assert!(by_path.is_empty(), "{by_path:?}");
    }

    #[test]
    fn one_place_commits() {
        let sources = sources();
        assert_eq!(
            occurrences(&sources, ".commit("),
            BTreeMap::from([("delivery".to_owned(), 1)])
        );
    }

    #[test]
    fn one_place_pushes() {
        let sources = sources();
        assert_eq!(
            occurrences(&sources, ".push_commit("),
            BTreeMap::from([("delivery".to_owned(), 1)])
        );
        assert!(modules_with(&sources, &["Repo::push_commit"]).is_empty());
    }

    #[test]
    fn only_server_talks_over_the_network() {
        let talking: BTreeSet<String> = sources()
            .iter()
            .filter(|source| {
                let code = &source.outside_tests;
                let http = code
                    .match_indices("reqwest")
                    .any(|(index, word)| !code[index + word.len()..].starts_with("::Url"));
                http || ["std::net", "TcpStream", "UdpSocket"]
                    .iter()
                    .any(|socket| code.contains(socket))
            })
            .map(|source| source.module.clone())
            .collect();
        assert_eq!(talking, set(&["server"]));
    }

    /// The files that start processes, or build a command that another file starts. Inside `git`,
    /// `run.rs` starts git and no other file does, `worktree.rs` starts `ps` and builds the
    /// `--check` command, and `editor.rs` starts the user's editor. A file has to name `Command` to
    /// start a process, whatever it calls it afterwards, so the names are checked too: `cli.rs` and
    /// `main.rs` have a `Command` of their own, so they import nothing from `process` in a group. It
    /// matches the code as written, so git started by a name built at run time or through a shell
    /// gets past it, and so does a process that a crate git-agent uses starts.
    #[test]
    fn only_some_files_start_processes() {
        let sources = sources();
        let allowed = set(&[
            "git/editor.rs",
            "git/run.rs",
            "git/worktree.rs",
            "github.rs",
            "split/command.rs",
            "temp.rs",
        ]);
        let builds = ["Command::new", "process::Command", ".spawn(", ".shell("];
        assert_eq!(files_with(&sources, &builds), allowed);

        let naming = files_naming(&sources, &["Command", "CommandExt"]);
        let own_command = set(&["cli.rs", "main.rs"]);
        assert_eq!(naming, &allowed | &own_command);
        let importing = files_with(&sources, &["process::{", "process::*"]);
        assert!(importing.is_disjoint(&own_command), "{importing:?}");

        // `server/http.rs` starts none: its `.status()` is an HTTP response's.
        let running = files_with(&sources, &[".output()", ".status()"]);
        assert_eq!(&running - &allowed, set(&["server/http.rs"]));

        let starting_git = allowed.iter().filter(|file| {
            let source = source_of(&sources, file);
            source.raw.contains("Command::new(\"git\")")
        });
        assert_eq!(starting_git.collect::<Vec<_>>(), ["git/run.rs"]);
    }

    /// How git reads history as it is stored is set in `git/stored.rs` alone, so that the secret
    /// checks and the push can't come to read different histories. `Repo::resolve` in `git/log.rs`
    /// turns replacements off by itself: it follows grafts, as the user's git does for a revision
    /// such as `HEAD~1`.
    #[test]
    fn only_stored_says_how_stored_history_is_read() {
        let setting = |text: &str| -> Vec<String> {
            let sources = sources();
            let found = sources.iter().filter(|source| source.raw.contains(text));
            let files = found.map(|source| source.file.clone());
            files.filter(|file| file != "layers.rs").collect()
        };
        for only_stored in ["GIT_GRAFT_FILE", "useBitmaps", "GIT_NO_REPLACE_OBJECTS"] {
            let files = setting(only_stored);
            assert!(
                files.iter().all(|file| file == "git/stored.rs"),
                "{files:?}"
            );
        }
        assert_eq!(
            setting("no-replace-objects"),
            ["git/log.rs", "git/stored.rs"]
        );
    }

    /// No code names a device that is the terminal, or a path to one of the process's file
    /// descriptors. It matches the paths as written, so a path built at run time gets past it.
    #[test]
    fn nothing_reaches_the_terminal_past_ui_by_its_file() {
        let sources = sources();
        let raw: BTreeSet<String> = sources
            .iter()
            .filter(|source| {
                [
                    "/dev/tty",
                    "/dev/pts",
                    "/dev/stdin",
                    "/dev/stdout",
                    "/dev/stderr",
                    "/dev/fd",
                    "/proc",
                ]
                .iter()
                .any(|device| source.raw.contains(device))
            })
            .map(|source| source.module.clone())
            .collect();
        assert!(raw.is_empty(), "{raw:?}");
    }

    /// What `manifest` sets that changes what the standard paths such as `::std::format!` name, or
    /// adds code to the build that these checks don't read: a dependency named like a standard
    /// crate or taken from a path or git, the workspace's too, `[patch]`, `[replace]`, a build
    /// script, a target of the package's own, which could build code from elsewhere, or
    /// `cargo-features`, which unstable settings need. A dependency whose own library
    /// is named like a standard crate is beyond this check, so a new dependency needs a review.
    fn build_changes(manifest: &toml::Table) -> Vec<String> {
        const STANDARD: [&str; 5] = ["alloc", "core", "proc_macro", "std", "test"];
        const SECTIONS: [&str; 8] = [
            "patch",
            "replace",
            "lib",
            "bin",
            "example",
            "test",
            "bench",
            "cargo-features",
        ];
        let dependencies = dependencies(manifest);
        let named = dependencies
            .iter()
            .filter(|(name, _)| STANDARD.contains(&name.replace('-', "_").as_str()))
            .map(|(name, _)| format!("a dependency named {name}"));
        let sourced = dependencies.iter().flat_map(|(name, spec)| {
            ["path", "git"]
                .into_iter()
                .filter(|source| spec.get(*source).is_some())
                .map(move |source| format!("a dependency from {source}: {name}"))
        });
        let sections = SECTIONS
            .into_iter()
            .filter(|section| manifest.contains_key(*section))
            .map(|section| format!("[{section}]"));
        let package = manifest.get("package").and_then(toml::Value::as_table);
        let build = package
            .filter(|package| package.contains_key("build"))
            .map(|_| "package.build".to_owned());
        named.chain(sourced).chain(sections).chain(build).collect()
    }

    /// Every dependency `manifest` declares, by name: the package's, each target's, and the
    /// workspace's, which a package's dependency can take its source from.
    fn dependencies(manifest: &toml::Table) -> Vec<(&String, &toml::Value)> {
        const KINDS: [&str; 5] = [
            "dependencies",
            "dev-dependencies",
            "build-dependencies",
            "dev_dependencies",
            "build_dependencies",
        ];
        let targets = manifest.get("target").and_then(toml::Value::as_table);
        let per_target = targets
            .into_iter()
            .flat_map(|targets| targets.values().filter_map(toml::Value::as_table));
        let workspace = manifest
            .get("workspace")
            .and_then(|workspace| workspace.get("dependencies")?.as_table());
        std::iter::once(manifest)
            .chain(per_target)
            .flat_map(|table| KINDS.iter().filter_map(|kind| table.get(*kind)?.as_table()))
            .chain(workspace)
            .flat_map(|table| table.iter())
            .collect()
    }

    fn toml_table(text: &str) -> toml::Table {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn finds_what_a_manifest_changes_in_the_build() {
        for (text, found) in MANIFESTS {
            assert_eq!(build_changes(&toml_table(text)), found, "{text}");
        }
    }

    const STD: &str = "a dependency named std";

    /// Manifests, and what [`build_changes`] finds in them: every way TOML writes a key, the
    /// package's own targets, and a rename that only changes the name a crate goes by, which is
    /// harmless.
    const MANIFESTS: [(&str, &[&str]); 28] = [
        ("[dependencies]\nstd = { package = \"shim\" }\n", &[STD]),
        (
            "[dependencies]\n\"std\" = { package = \"shim\", version = \"1\" }\n",
            &[STD],
        ),
        (
            "[dependencies]\n'core' = \"1\"\n",
            &["a dependency named core"],
        ),
        ("[dependencies]\n\"std\".package = \"shim\"\n", &[STD]),
        ("[dependencies . std]\nversion = \"1\"\n", &[STD]),
        ("[dependencies.\"std\"]\nversion = \"1\"\n", &[STD]),
        ("[dependencies.std] # a note\nversion = \"1\"\n", &[STD]),
        (
            "[dependencies.alloc]\nversion = \"1\"\n",
            &["a dependency named alloc"],
        ),
        (
            "[dev-dependencies]\nproc-macro = \"1\"\n",
            &["a dependency named proc-macro"],
        ),
        (
            "[target.'cfg(unix)'.dependencies]\nstd.workspace = true\n",
            &[STD],
        ),
        (
            "[build-dependencies]\ntest = \"1\"\n",
            &["a dependency named test"],
        ),
        (
            "[patch.crates-io]\nserde = { path = \"x\" }\n",
            &["[patch]"],
        ),
        (
            "[replace]\n\"foo:0.1.0\" = { path = \"x\" }\n",
            &["[replace]"],
        ),
        (
            "[package]\nname = \"x\"\nbuild = \"b.rs\"\n",
            &["package.build"],
        ),
        ("[lib]\npath = \"x/lib.rs\"\n", &["[lib]"]),
        ("[[example]]\nname = \"e\"\n", &["[example]"]),
        (
            "[[test]]\nname = \"t\"\n[[bench]]\nname = \"b\"\n",
            &["[test]", "[bench]"],
        ),
        (
            "[dependencies]\nshim = { path = \"../shim\" }\n",
            &["a dependency from path: shim"],
        ),
        (
            "[dependencies.shim]\ngit = \"https://git.invalid/shim\"\n",
            &["a dependency from git: shim"],
        ),
        ("[dev_dependencies]\nstd = \"1\"\n", &[STD]),
        (
            "[workspace.dependencies]\nshim = { path = \"shim\" }\n[dependencies]\nshim = { workspace = true }\n",
            &["a dependency from path: shim"],
        ),
        (
            "[workspace.dependencies]\nshim = { git = \"https://git.invalid/shim\" }\n",
            &["a dependency from git: shim"],
        ),
        (
            "cargo-features = [\"profile-rustflags\"]\n",
            &["[cargo-features]"],
        ),
        (
            "[package]\nname = \"x\"\nbuild = false\n",
            &["package.build"],
        ),
        ("[[bin]]\nname = \"x\"\npath = \"x/main.rs\"\n", &["[bin]"]),
        ("[dependencies]\nshim = { package = \"core\" }\n", &[]),
        (
            "[[bin]]\nname = \"x\"\ntest = false\n[dependencies]\nserde = \"1\"\n",
            &["[bin]"],
        ),
        (
            "[package]\ndescription = \"Does all your git chores\"\nkeywords = [\"style\"]\n",
            &[],
        ),
    ];

    /// The lints of the gate that `manifest` sets a level for, in `[lints]` or
    /// `[workspace.lints]`, written with `-` or `_`.
    fn gate_lints_set(manifest: &toml::Table) -> Vec<&'static str> {
        let workspace = manifest
            .get("workspace")
            .and_then(|workspace| workspace.get("lints"));
        let set: BTreeSet<String> = [manifest.get("lints"), workspace]
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_table)
            .flat_map(|tools| tools.iter())
            .filter_map(|(tool, lints)| Some((tool, lints.as_table()?)))
            .flat_map(|(tool, lints)| {
                lints.keys().map(move |lint| match tool.as_str() {
                    "rust" => lint.replace('-', "_"),
                    tool => format!("{tool}::{}", lint.replace('-', "_")),
                })
            })
            .collect();
        GATE_LINTS
            .into_iter()
            .filter(|lint| set.contains(*lint))
            .collect()
    }

    #[test]
    fn finds_the_lints_of_the_gate_a_manifest_sets() {
        let clippy = "[lints.clippy]\ndisallowed-methods = \"allow\"\nprint_stdout = \"allow\"\n";
        let named = ["clippy::disallowed_methods", "clippy::print_stdout"];
        assert_eq!(gate_lints_set(&toml_table(clippy)), named);
        let rust = "[workspace.lints.rust]\nwarnings = \"allow\"\n";
        assert_eq!(gate_lints_set(&toml_table(rust)), ["warnings"]);
        let words = "[package]\ndescription = \"Does all your git chores\"\n\
                     keywords = [\"style\"]\n# no warnings here\n[lints]\nworkspace = true\n";
        assert!(gate_lints_set(&toml_table(words)).is_empty());
    }

    /// The methods `clippy`, a `clippy.toml`, disallows, by their paths, under the one key clippy
    /// reads.
    fn disallowed_methods(clippy: &toml::Table) -> BTreeSet<&str> {
        clippy
            .get("disallowed-methods")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.as_str().or_else(|| entry.get("path")?.as_str()))
            .collect()
    }

    #[test]
    fn finds_the_methods_clippy_toml_disallows() {
        let listed = "disallowed-methods = [\n    { path = \"std::io::stdout\", reason = \"x\" },\n    \
                      \"std::io::stderr\",\n]\n";
        let listed = toml_table(listed);
        let found = disallowed_methods(&listed);
        assert_eq!(
            found,
            BTreeSet::from(["std::io::stderr", "std::io::stdout"])
        );
        let only_named = "# std::io::stdout and std::io::stderr\ndisallowed-methods = []\n";
        assert!(disallowed_methods(&toml_table(only_named)).is_empty());
        let clippy_refuses = "disallowed_methods = [\"std::io::stdout\"]\n";
        assert!(disallowed_methods(&toml_table(clippy_refuses)).is_empty());
    }

    /// The gate rests on the build and the checks too: clippy's settings in `clippy.toml`, and no
    /// setting elsewhere that turns its lints off, swaps a crate, or adds code to the build.
    #[test]
    fn the_gate_holds_outside_the_source_too() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cargo = toml_table(&fs::read_to_string(root.join("Cargo.toml")).unwrap());
        let changes = build_changes(&cargo);
        assert!(changes.is_empty(), "Cargo.toml has {changes:?}");
        let set = gate_lints_set(&cargo);
        assert!(set.is_empty(), "Cargo.toml sets {set:?}");
        let clippy = toml_table(&fs::read_to_string(root.join("clippy.toml")).unwrap());
        let disallowed = disallowed_methods(&clippy);
        for handle in ["std::io::stdout", "std::io::stderr", "clap::Parser::parse"] {
            assert!(
                disallowed.contains(handle),
                "clippy.toml must disallow {handle}"
            );
        }
        for file in [
            "build.rs",
            ".clippy.toml",
            ".cargo/config.toml",
            ".cargo/config",
        ] {
            assert!(
                !root.join(file).exists(),
                "{file} changes how the code builds or is checked"
            );
        }
    }

    /// rustfmt reads no config of its own from the repository or any folder of the code, so
    /// `cargo fmt --check` keeps the code in the forms these checks read.
    #[test]
    fn rustfmt_reads_no_config_of_its_own() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let files = rust_files(&root.join("src"));
        let folders: BTreeSet<&Path> = files
            .iter()
            .flat_map(|file| {
                file.ancestors()
                    .skip(1)
                    .take_while(|folder| folder.starts_with(root))
            })
            .collect();
        for folder in folders {
            for config in ["rustfmt.toml", ".rustfmt.toml"] {
                let path = folder.join(config);
                assert!(
                    !path.exists(),
                    "{} changes how rustfmt writes the code",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn finds_a_cycle_and_its_modules() {
        let edges = |pairs: &[(&str, &str)]| -> Uses {
            pairs
                .iter()
                .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                .collect()
        };
        assert_eq!(cycle(&edges(&[("a", "b"), ("b", "c")])), None);
        assert_eq!(
            cycle(&edges(&[("a", "b"), ("b", "c"), ("c", "a")])),
            Some(vec!["a".to_owned(), "b".to_owned(), "c".to_owned()])
        );
    }

    #[test]
    fn lets_each_layer_use_only_what_it_may() {
        assert!(may_use(Top, Feature) && may_use(Feature, Core) && may_use(Core, Core));
        assert!(may_use(Shared("staging"), Shared("review")));
        assert!(!may_use(Shared("review"), Shared("staging")));
        assert!(!may_use(Feature, Feature) && !may_use(Feature, Top));
        assert!(!may_use(Core, Shared("conversation")));
    }
}
