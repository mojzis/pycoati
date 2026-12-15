//! Tree-sitter based parsing of Python source files.
//!
//! Walks the syntax tree iteratively using a [`tree_sitter::TreeCursor`] and
//! emits one [`crate::TestRecord`] per pytest-collectable test function:
//!
//! * Top-level `def test_*` and `async def test_*`, with or without
//!   decorators (`@pytest.mark.parametrize`, `@pytest.mark.anyio`, etc.).
//!   Decorated defs live under a `decorated_definition` node which the
//!   walker unwraps.
//! * Methods named `test_*` inside classes whose name starts with `Test`,
//!   matching pytest's default collection rule. Nodeid is
//!   `<file>::<ClassName>::<method>` to align with pytest's output.
//! * Methods named `test*` inside any class that subclasses
//!   `unittest.TestCase` / `IsolatedAsyncioTestCase` — resolved through the
//!   import map, directly or through a chain of same-file base classes —
//!   whatever the class is called, as unittest's loader collects them.
//! * The same, recursively, for classes nested inside a collected class:
//!   pytest collects them too, with nodeid `<file>::Outer::Inner::<method>`.
//! * Test methods inherited from a base class defined in the same file and
//!   not overridden, collected on each subclass as
//!   `<file>::<Subclass>::<method>` at the base's line, as pytest does.
//!
//! Functions nested inside other functions are deliberately not collected —
//! pytest does not collect them either.
//!
//! `assertion_count` reflects the number of effective assertion sites in
//! each test function's body — `assert_statement` nodes, `with
//! pytest.raises(...)` / `with raises(...)` blocks, `self.assertXxx(...)`
//! calls inside a class, and bare Mock-API assertion statements
//! (`m.assert_called_once_with(1)`). `mock_assertion_count` is the subset
//! that inspects a Mock-API attribute (see [`reads_mock_api`] and
//! [`unittest_assert_targets_mock_api`]); a raises block is never in it.
//! [`only_asserts_on_mock`](crate::TestRecord) is `true` when the test has
//! at least one assertion site and every one of them is in that subset.
//!
//! Per-test AST counts (Run 3 phase 1):
//!
//! * `patch_decorator_count` — `@patch`, `@mock.patch`, `@patch.object`, or
//!   any `@<something>.patch` decorator on the test function (or on its
//!   wrapping `decorated_definition`), plus any decorator resolving to a
//!   `patch*` variant through the import map.
//! * `mock_construction_count` — calls in the body resolving to a Mock-API
//!   constructor or `patch*` variant (see [`mock_api_call_name`]).
//! * `patch_call_count` — body-level patches: the `patch*` subset of the
//!   constructions plus `mocker.patch*` stub calls. Feeds the score's patch
//!   term only, never the `mock_overuse` sum.
//! * `setup_to_assertion_ratio` — `(first_assert_line - def_line) /
//!   assertion_sites` as `f64`, using tree-sitter `start_position()` row
//!   deltas, where an assertion site is an `assert_statement`, a raises
//!   block or a bare Mock-API assertion call. When the body has none, the
//!   numerator becomes `last_body_line - def_line` and the denominator is
//!   `1`, so zero-assert setup-heavy tests naturally rank high on the
//!   suspicion-score axis — unless the body carries external verification,
//!   in which case the first verification call site plays the assertion's
//!   role.
//! * `external_verification_count` — call sites that check a child
//!   process's exit status, so that a failure outside this process still
//!   fails the test. See [`crate::verification`] for the matched shapes and
//!   for why the inference stops where it does.
//! * `fingerprint` — [`crate::accept::fingerprint`] of the test's source
//!   (decorators included), used to lapse an accepted finding when the test
//!   it was recorded against changes.
//! * `called_names` — raw, sorted, deduped dot-joined attribute chain at
//!   the `function` child of every `call_expression` in the test body,
//!   minus calls whose head chain starts with `self.`. Phase 2 resolves
//!   these against the file's [`crate::sut_calls::ImportMap`] and replaces
//!   the field with the project-internal subset.
//!
//! Per-file AST counts (returned alongside the per-test records via
//! [`ParsedFile`]):
//!
//! * `mock_construction_count` — sum of the per-test counts: calls whose
//!   head resolves through the import map to a Mock-API constructor or
//!   `patch*` variant (see [`mock_api_call_name`]).
//! * `patch_decorator_count` — sum of the per-test counts.
//! * `fixture_count` — number of `@pytest.fixture` / `@fixture` decorators
//!   anywhere in the file (counted on any `decorated_definition`, not just
//!   tests).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

use crate::accept::fingerprint;
use crate::assertion_helpers::{
    catches_failing_exception, is_checking_context_manager, is_failing_exception,
    is_library_assertion_call,
};
use crate::mock_api::{
    chain_constructs_a_mock, is_mock_api_attribute, is_mock_assert_method,
    is_mock_assertion_helper, is_mock_construction_call, is_mocker_patch_head, is_patch_call,
    is_stub_call_head, qualify_unbound_mock_name,
};
use crate::parametrize::{self, ModuleConstants};
use crate::sut_calls::{canonicalize_called_name, dotted_head, is_at_or_under, ImportMap};
use crate::verification::{
    is_checkable_subprocess_call, is_checked_subprocess_call, is_returncode_check,
    is_subprocess_name, is_suppress_context_manager, CHECK_KEYWORD, TRUE_LITERAL,
};
use crate::TestRecord;

/// What [`parse_python_file`] returns: the per-test records plus per-file
/// aggregates and the import map needed for Phase 2 sut-call resolution.
///
/// Lives in the crate-private `parser` module; nothing outside the crate
/// touches the parser's structured output — the public entry point is
/// [`crate::run_static`], which returns a fully-populated
/// [`crate::Inventory`].
#[derive(Debug, Clone, Default)]
pub struct ParsedFile {
    pub test_functions: Vec<TestRecord>,
    /// Sum of `mock_construction_count` across every test record.
    pub mock_construction_count: u64,
    /// Sum of `patch_decorator_count` across every test record.
    pub patch_decorator_count: u64,
    /// Sum across every test body of `call_expression` heads matching
    /// [`crate::mock_api::STUB_HEADS`] — fixture-driven patching via
    /// `monkeypatch.*` or `mocker.*`.
    pub stubs_count: u64,
    /// Count of `@pytest.fixture` / `@fixture` decorators anywhere in the file.
    pub fixture_count: u64,
    /// Per-file import map for Phase 2 sut-call resolution.
    pub import_map: ImportMap,
    /// The fixtures this file defines, for the case count of tests here and,
    /// when it is a `conftest.py`, below it.
    pub fixtures: parametrize::Fixtures,
    /// The fixtures each test requests by name, by nodeid.
    pub requested_fixtures: BTreeMap<String, Vec<String>>,
}

/// Build a tree-sitter parser pre-configured with the Python grammar.
fn python_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .context("failed to load tree-sitter Python grammar")?;
    Ok(parser)
}

/// Parse one Python source file and return the per-test records plus
/// per-file aggregates and the import map.
///
/// The supplied `file_path` is used to build pytest-style nodeids
/// (`<path>::<test_name>` for module-level tests, `<path>::<Class>::<test>`
/// for class-nested tests); it is otherwise opaque to the parser.
pub fn parse_python_file(source: &str, file_path: &Path) -> Result<ParsedFile> {
    let mut parser = python_parser()?;
    let tree = parser.parse(source, None).context("tree-sitter returned no tree")?;
    let root = tree.root_node();
    let bytes = source.as_bytes();

    // The import map is built before the tests are walked: resolving a call
    // head against it (`sp.run` → `subprocess.run`) is part of building each
    // record, not a later pass.
    let import_map = build_import_map(root, bytes);

    let mut parsed = ParsedFile::default();
    collect_module_tests(root, bytes, file_path, &import_map, &mut parsed);
    parsed.fixture_count = count_fixture_decorators(root, bytes);
    parsed.import_map = import_map;
    parsed.fixtures = parametrize::fixture_defs(root, bytes);
    // The file's own fixtures; callers that know the `conftest.py` files
    // above it run the same pass again with those added.
    parametrize::forget_counts_reaching_params(
        &mut parsed.test_functions,
        &parsed.requested_fixtures,
        &parsed.fixtures,
    );
    Ok(parsed)
}

/// What the enclosing scope contributes to one test: pytest's nodeid
/// prefix, the names the class replaced with a test double for every method
/// in it — a class-level `@patch`, or a `setUp` that starts a patcher — and
/// the same-file helpers a call may verify through. Module-level tests carry
/// [`ClassContext::module`].
#[derive(Clone, Copy)]
struct ClassContext<'a> {
    prefix: Option<&'a str>,
    /// Dotted names replaced with a double for this method by its class or
    /// a same-file base: a class `@patch` that covers the method, or a
    /// setup hook that runs before it. Borrowed because the set is computed
    /// once per class (and defining base) and shared by those methods.
    shadows: &'a BTreeSet<String>,
    /// Module-level functions whose body holds a non-mock assertion.
    module_helpers: &'a BTreeSet<String>,
    /// Methods reachable on the enclosing class — its own or inherited from
    /// a same-file base, each name resolved to its nearest definition —
    /// whose body holds a non-mock assertion, reached as
    /// `self.<name>(...)`. Empty at module level.
    method_helpers: &'a BTreeSet<String>,
    /// Module-level classes that are `unittest.TestCase` subclasses,
    /// directly or through a same-file base chain.
    test_cases: &'a BTreeSet<String>,
    /// Names of every module-level `def` and `class`. They shadow a
    /// Mock-API name of the same spelling (`class Mock:` in the test file).
    module_names: &'a BTreeSet<String>,
    /// Name prefix a function needs to be collected here: pytest's `test_`
    /// by default, unittest's `test` inside a `TestCase` subclass.
    test_prefix: &'static str,
    /// Cases every test here is multiplied by before its own decorators:
    /// the module's `pytestmark`, and the `parametrize` marks of the
    /// enclosing classes and their same-file bases. `None` when one of them
    /// is not visible — see [`crate::parametrize`].
    case_factor: Option<u64>,
    /// Names bound in the bodies of the enclosing class and its same-file
    /// bases. A test's decorators are evaluated there, so these names are
    /// not the module's constants. Empty at module level.
    class_bindings: &'a BTreeSet<String>,
}

/// Test-function name prefix collected at module level and in `Test*`
/// classes. Deliberately narrower than pytest's own default
/// (`python_functions = test`, which also takes `def testfoo()`); the
/// historical rule, kept so existing inventories do not shift.
const PYTEST_TEST_PREFIX: &str = "test_";

/// Test-method name prefix `unittest`'s loader collects in a `TestCase`
/// subclass — `testLegacyName` included.
const UNITTEST_TEST_PREFIX: &str = "test";

/// Class-name prefix pytest collects (`python_classes` default).
const PYTEST_CLASS_PREFIX: &str = "Test";

/// Canonical names of the `unittest` base classes whose subclasses pytest
/// collects regardless of name. Matched after canonicalizing a base
/// expression through the import map.
const UNITTEST_CASE_BASES: &[&str] = &[
    "unittest.TestCase",
    "unittest.IsolatedAsyncioTestCase",
    "unittest.case.TestCase",
    "unittest.async_case.IsolatedAsyncioTestCase",
];

/// Shared empty set for scopes that contribute nothing.
static EMPTY_NAMES: BTreeSet<String> = BTreeSet::new();

impl<'a> ClassContext<'a> {
    /// A module-level test: no nodeid prefix, no class-installed doubles,
    /// no methods — only the module's helpers.
    fn module(
        module_helpers: &'a BTreeSet<String>,
        test_cases: &'a BTreeSet<String>,
        module_names: &'a BTreeSet<String>,
        case_factor: Option<u64>,
    ) -> Self {
        Self {
            prefix: None,
            shadows: &EMPTY_NAMES,
            module_helpers,
            method_helpers: &EMPTY_NAMES,
            test_cases,
            module_names,
            test_prefix: PYTEST_TEST_PREFIX,
            case_factor,
            class_bindings: &EMPTY_NAMES,
        }
    }
}

/// What stays fixed while one file is walked: its bytes, the path nodeids
/// are built from, its import map and its module-level classes.
#[derive(Clone, Copy)]
struct FileCtx<'a> {
    source: &'a [u8],
    file_path: &'a Path,
    imports: &'a ImportMap,
    classes: &'a ModuleClasses<'a>,
    /// Module-level `NAME = <expr>` bindings, read when a `parametrize`
    /// names its cases through a constant.
    consts: &'a ModuleConstants<'a>,
}

/// Iterate the immediate children of the module and dispatch on node kind:
/// `function_definition`s (top-level tests) and `class_definition`s (test
/// containers), either one possibly wrapped by a `decorated_definition`.
fn collect_module_tests(
    module: Node<'_>,
    source: &[u8],
    file_path: &Path,
    imports: &ImportMap,
    out: &mut ParsedFile,
) {
    let module_helpers = verifying_helpers(module, source, imports);
    let classes = module_classes(module, source);
    let consts = ModuleConstants::collect(module, source);
    let file = FileCtx { source, file_path, imports, classes: &classes, consts: &consts };
    let test_cases = test_case_classes(&classes, source, imports);
    let module_names = module_level_names(module, source);
    let module_scope = parametrize::Scope { consts: &consts, shadowed: &EMPTY_NAMES };
    let module_ctx = ClassContext::module(
        &module_helpers,
        &test_cases,
        &module_names,
        parametrize::pytestmark_factor(module, source, module_scope),
    );
    let mut cursor = module.walk();
    for child in module.children(&mut cursor) {
        if let Some((func, decorated)) = unwrap_definition(child, "function_definition") {
            try_collect_test_function(func, decorated, file, module_ctx, out);
        } else if let Some((class, decorated)) = unwrap_definition(child, "class_definition") {
            collect_class_tests(class, decorated, file, module_ctx, out);
        }
    }
}

/// `child` as a definition of `kind` (`function_definition` or
/// `class_definition`), paired with the `decorated_definition` wrapping it,
/// if any.
fn unwrap_definition<'t>(child: Node<'t>, kind: &str) -> Option<(Node<'t>, Option<Node<'t>>)> {
    if child.kind() == kind {
        return Some((child, None));
    }
    if child.kind() != "decorated_definition" {
        return None;
    }
    let inner = child.child_by_field_name("definition")?;
    (inner.kind() == kind).then_some((inner, Some(child)))
}

/// Walk a `class_definition`'s body collecting its test methods, then
/// recurse into nested classes.
///
/// A class is collected when its name starts with `Test` (pytest's default
/// rule) or it subclasses `unittest.TestCase` (see [`class_is_test_case`]).
/// In a `TestCase` subclass every `test*` method is collected, as unittest's
/// loader does; elsewhere `test_*`. Nested classes are collected under the
/// same rule, but only inside a collected non-`TestCase` class — pytest
/// recurses no further — with the nodeid `<file>::Outer::Inner::test_x`.
///
/// Same-file base classes are resolved through [`same_file_mro`]. A test
/// method a base defines and no nearer class rebinds is collected under
/// this class (`<file>::Leaf::test_inherited`, at the base's line), named
/// by this class's prefix rule. `self.<helper>` resolves to the nearest
/// definition, setup hooks follow `super()` (see [`setup_hook_doubles`]),
/// and a class `@patch` covers the methods its class has when it runs (see
/// [`class_decorator_doubles`]). Inherited nested classes are not followed.
///
/// `parent` is the enclosing scope: the module context, or the outer class
/// for a nested one. A nested class inherits nothing from its outer class
/// but the nodeid prefix: a class-level `@patch` or a `setUp` applies only
/// to the class it is written on, and `self.<helper>` resolves on the
/// inner class.
fn collect_class_tests(
    class_node: Node<'_>,
    class_decorated: Option<Node<'_>>,
    file: FileCtx<'_>,
    parent: ClassContext<'_>,
    out: &mut ParsedFile,
) {
    let FileCtx { source, imports, .. } = file;
    let Some(class_name) = node_name(class_node, source) else {
        return;
    };
    let is_test_case = class_is_test_case(class_node, source, imports, parent.test_cases);
    if !class_name.starts_with(PYTEST_CLASS_PREFIX) && !is_test_case {
        return;
    }
    let Some(body) = class_node.child_by_field_name("body") else {
        return;
    };
    let prefix = match parent.prefix {
        Some(outer) => format!("{outer}::{class_name}"),
        None => class_name.to_string(),
    };
    let leaf = ModuleClass { node: class_node, decorated: class_decorated };
    let mro = same_file_mro(leaf, file.classes, source);
    let methods = resolved_methods(&mro, source);
    let method_helpers: BTreeSet<String> = methods
        .iter()
        .filter(|m| m.body_verifies(source, imports))
        .map(|m| m.name.clone())
        .collect();
    // The doubles a test runs under depend on which class defines it: a
    // class `@patch` does not reach methods added by a subclass.
    let setup_doubles = setup_hook_doubles(&mro, source, imports);
    let shadows_at: Vec<BTreeSet<String>> = (0..mro.len())
        .map(|depth| {
            let mut shadows = setup_doubles.clone();
            shadows.extend(class_decorator_doubles(&mro, depth, file));
            shadows
        })
        .collect();
    let Some(leaf_shadows) = shadows_at.first() else {
        return;
    };
    let class_bindings: BTreeSet<String> = mro
        .iter()
        .filter_map(|c| c.node.child_by_field_name("body"))
        .flat_map(|b| parametrize::body_bindings(b, source))
        .collect();
    let class = ClassContext {
        prefix: Some(&prefix),
        shadows: leaf_shadows,
        module_helpers: parent.module_helpers,
        method_helpers: &method_helpers,
        test_cases: parent.test_cases,
        module_names: parent.module_names,
        test_prefix: if is_test_case { UNITTEST_TEST_PREFIX } else { PYTEST_TEST_PREFIX },
        case_factor: class_case_factor(&mro, parent, file),
        class_bindings: &class_bindings,
    };

    // Inherited methods first, the farthest base first, as pytest emits a
    // `Test*` hierarchy. Not load-bearing: `lib.rs` re-sorts each file's
    // records by line.
    let mut inherited: Vec<&ResolvedMethod<'_>> = methods.iter().filter(|m| m.depth > 0).collect();
    inherited.sort_by_key(|m| Reverse(m.depth));
    for method in inherited {
        let Some(shadows) = shadows_at.get(method.depth) else {
            continue;
        };
        let ctx = ClassContext { shadows, ..class };
        try_collect_test_function(method.definition, method.decorated, file, ctx, out);
    }

    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        if let Some((func, decorated)) = unwrap_definition(child, "function_definition") {
            try_collect_test_function(func, decorated, file, class, out);
        } else if let Some((nested, decorated)) = unwrap_definition(child, "class_definition") {
            // pytest's unittest collector yields only the loader's test
            // names and never recurses into nested classes.
            if !is_test_case {
                collect_class_tests(nested, decorated, file, class, out);
            }
        }
    }
}

/// The case factor of a class's tests before their own decorators: the
/// enclosing scope's, times the `parametrize` decorators and `pytestmark`
/// of every class in its same-file MRO (pytest reads marks across the MRO).
///
/// Class decorators are evaluated in the enclosing scope, so they see
/// `parent`'s bindings; a `pytestmark` in a class body sees that body's.
fn class_case_factor(
    mro: &[ModuleClass<'_>],
    parent: ClassContext<'_>,
    file: FileCtx<'_>,
) -> Option<u64> {
    let outer = parametrize::Scope { consts: file.consts, shadowed: parent.class_bindings };
    mro.iter().fold(parent.case_factor, |acc, class| {
        let decorators = parametrize::decorators_factor(class.decorated, file.source, outer);
        let body = class.node.child_by_field_name("body").map_or(Some(1), |b| {
            let own = parametrize::body_bindings(b, file.source);
            let scope = parametrize::Scope { consts: file.consts, shadowed: &own };
            parametrize::pytestmark_factor(b, file.source, scope)
        });
        parametrize::combine(acc, parametrize::combine(decorators, body))
    })
}

/// A module-level class: its `class_definition` and the
/// `decorated_definition` wrapping it, if any.
#[derive(Clone, Copy, Debug)]
struct ModuleClass<'t> {
    node: Node<'t>,
    decorated: Option<Node<'t>>,
}

/// Module-level classes by name, every binding of a name in source order.
type ModuleClasses<'t> = BTreeMap<String, Vec<ModuleClass<'t>>>;

/// Every class defined directly in the module, keyed by name.
fn module_classes<'t>(module: Node<'t>, source: &[u8]) -> ModuleClasses<'t> {
    let mut cursor = module.walk();
    let mut classes: ModuleClasses<'t> = BTreeMap::new();
    for child in module.children(&mut cursor) {
        let Some((node, decorated)) = unwrap_definition(child, "class_definition") else {
            continue;
        };
        if let Some(name) = node_name(node, source) {
            classes.entry(name.to_string()).or_default().push(ModuleClass { node, decorated });
        }
    }
    classes
}

/// The module-level class `name` is bound to where a class statement
/// starting at byte `at` evaluates its bases: the last binding before it.
/// `class TestX(TestX):` thus extends the earlier `TestX`.
fn resolve_class<'t>(
    classes: &ModuleClasses<'t>,
    name: &str,
    at: usize,
) -> Option<ModuleClass<'t>> {
    classes.get(name)?.iter().rev().find(|c| c.node.start_byte() < at).copied()
}

/// `leaf` followed by the same-file classes it inherits from, nearest
/// first: a depth-first, left-to-right walk of plain-name bases that
/// resolve to a module-level class (see [`resolve_class`]). Each class
/// appears once. Imported and dotted bases end the walk on their branch.
/// Depth-first matches Python's C3 MRO except in diamond hierarchies,
/// where it can visit a shared base before a sibling.
fn same_file_mro<'t>(
    leaf: ModuleClass<'t>,
    classes: &ModuleClasses<'t>,
    source: &[u8],
) -> Vec<ModuleClass<'t>> {
    fn visit<'t>(
        class: ModuleClass<'t>,
        classes: &ModuleClasses<'t>,
        source: &[u8],
        seen: &mut BTreeSet<usize>,
        out: &mut Vec<ModuleClass<'t>>,
    ) {
        if !seen.insert(class.node.id()) {
            return;
        }
        out.push(class);
        let at = class.node.start_byte();
        for base in base_class_chains(class.node, source) {
            if let Some(base_class) = resolve_class(classes, &base, at) {
                visit(base_class, classes, source, seen, out);
            }
        }
    }
    let mut out = Vec::new();
    visit(leaf, classes, source, &mut BTreeSet::new(), &mut out);
    out
}

/// The definition a method name resolves to on the leaf of an MRO: the one
/// in the nearest class, at `depth` (0 is the leaf).
struct ResolvedMethod<'t> {
    depth: usize,
    name: String,
    definition: Node<'t>,
    decorated: Option<Node<'t>>,
}

impl ResolvedMethod<'_> {
    /// True iff the body holds a non-mock assertion, making the method a
    /// helper a `self.<name>(...)` call verifies through.
    fn body_verifies(&self, source: &[u8], imports: &ImportMap) -> bool {
        self.definition
            .child_by_field_name("body")
            .is_some_and(|body| body_has_real_assertion(body, source, imports, true))
    }
}

/// Every method name reachable on the leaf of `mro`, resolved to its
/// nearest definition, in MRO order and source order within a class.
/// Within one class body the last definition of a name wins, as Python
/// rebinds it. A nearer non-function binding of the name (`test_x = None`,
/// a nested class) hides a base method and resolves to nothing here.
fn resolved_methods<'t>(mro: &[ModuleClass<'t>], source: &[u8]) -> Vec<ResolvedMethod<'t>> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for (depth, class) in mro.iter().enumerate() {
        let Some(body) = class.node.child_by_field_name("body") else {
            continue;
        };
        let mut cursor = body.walk();
        let children: Vec<Node<'t>> = body.children(&mut cursor).collect();
        let mut class_methods = Vec::new();
        for child in children.into_iter().rev() {
            if let Some((definition, decorated)) = unwrap_definition(child, "function_definition") {
                let Some(name) = node_name(definition, source) else {
                    continue;
                };
                if seen.insert(name.to_string()) {
                    class_methods.push(ResolvedMethod {
                        depth,
                        name: name.to_string(),
                        definition,
                        decorated,
                    });
                }
            } else if let Some(name) = non_function_binding(child, source) {
                seen.insert(name.to_string());
            }
        }
        class_methods.reverse();
        out.extend(class_methods);
    }
    out
}

/// The name a class-body statement binds to something other than a
/// function: a nested class, or a plain `name = ...` assignment.
fn non_function_binding<'s>(child: Node<'_>, source: &'s [u8]) -> Option<&'s str> {
    if let Some((class, _)) = unwrap_definition(child, "class_definition") {
        return node_name(class, source);
    }
    if child.kind() != "expression_statement" {
        return None;
    }
    let assignment = child.named_child(0).filter(|n| n.kind() == "assignment")?;
    let left = assignment.child_by_field_name("left").filter(|n| n.kind() == "identifier")?;
    left.utf8_text(source).ok()
}

/// Targets of the class-level `@patch` decorators in `mro` that wrap a
/// method defined on `mro[depth]`. `mock.patch` as a class decorator wraps
/// the test methods its class has when the decorator runs — its own and
/// inherited ones — so the decorator on `mro[i]` covers `mro[depth]` iff
/// `mro[depth]` is `mro[i]` or one of its same-file bases.
fn class_decorator_doubles(
    mro: &[ModuleClass<'_>],
    depth: usize,
    file: FileCtx<'_>,
) -> Vec<String> {
    let Some(defining) = mro.get(depth) else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    for class in mro {
        let Some(decorated) = class.decorated else {
            continue;
        };
        let covers = class.node.id() == defining.node.id()
            || same_file_mro(*class, file.classes, file.source)
                .iter()
                .any(|ancestor| ancestor.node.id() == defining.node.id());
        if covers {
            targets.extend(decorator_patch_targets(decorated, file.source, file.imports));
        }
    }
    targets
}

/// The dotted names of a class's base-class expressions, in source order.
/// Keyword arguments (`metaclass=...`) and computed bases are skipped.
fn base_class_chains(class_node: Node<'_>, source: &[u8]) -> Vec<String> {
    let Some(bases) = class_node.child_by_field_name("superclasses") else {
        return Vec::new();
    };
    let mut cursor = bases.walk();
    let chains = bases
        .named_children(&mut cursor)
        .filter_map(|base| attribute_chain_text(base, source))
        .collect();
    chains
}

/// True iff a class subclasses `unittest.TestCase` /
/// `IsolatedAsyncioTestCase`: one of its bases canonicalizes to a
/// [`UNITTEST_CASE_BASES`] entry, or names a module-level class already
/// known to be one (`known`, see [`test_case_classes`]).
fn class_is_test_case(
    class_node: Node<'_>,
    source: &[u8],
    imports: &ImportMap,
    known: &BTreeSet<String>,
) -> bool {
    base_class_chains(class_node, source).iter().any(|base| {
        known.contains(base)
            || UNITTEST_CASE_BASES.contains(&canonicalize_called_name(base, imports).as_str())
    })
}

/// Names of the module-level classes that subclass `unittest.TestCase`,
/// directly or through a chain of same-file base classes
/// (`class Base(TestCase)`, `class Leaf(Base)`). Iterated to a fixpoint so
/// definition order does not matter; bases imported from another module are
/// resolved only when they are a `unittest` base themselves.
fn test_case_classes(
    classes: &ModuleClasses<'_>,
    source: &[u8],
    imports: &ImportMap,
) -> BTreeSet<String> {
    let mut known = BTreeSet::new();
    loop {
        let before = known.len();
        for (name, bindings) in classes {
            if bindings.iter().any(|c| class_is_test_case(c.node, source, imports, &known)) {
                known.insert(name.clone());
            }
        }
        if known.len() == before {
            return known;
        }
    }
}

/// Every `function_definition` directly in `container` — a module or a
/// class body — unwrapping `decorated_definition`s.
fn direct_function_defs(container: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = container.walk();
    let defs = container
        .children(&mut cursor)
        .filter_map(|child| unwrap_definition(child, "function_definition").map(|(def, _)| def))
        .collect();
    defs
}

/// Names of the module-level functions whose body holds a non-mock
/// effective assertion (see [`body_has_real_assertion`]). These are the
/// same-file helpers a test call can verify through; class methods resolve
/// through [`resolved_methods`] instead.
fn verifying_helpers(module: Node<'_>, source: &[u8], imports: &ImportMap) -> BTreeSet<String> {
    direct_function_defs(module)
        .into_iter()
        .filter(|func| {
            func.child_by_field_name("body")
                .is_some_and(|body| body_has_real_assertion(body, source, imports, false))
        })
        .filter_map(|func| node_name(func, source).map(String::from))
        .collect()
}

/// True iff a helper body holds at least one non-mock effective assertion:
/// an `assert` that does not target the Mock API, a raises block, a library
/// assertion helper or checking `with` block, a guarded
/// `raise AssertionError`, or — inside a class — a
/// `self.assertXxx(...)` call that does not target the Mock API.
///
/// Calls to *other* same-file helpers are not followed: one level of
/// indirection is the whole rule. Bare mock `assert_*` calls are mock
/// assertions and do not qualify a helper.
fn body_has_real_assertion(
    body: Node<'_>,
    source: &[u8],
    imports: &ImportMap,
    in_class: bool,
) -> bool {
    let mut asserts = Vec::new();
    collect_asserts(body, &mut asserts);
    if asserts.iter().any(|a| !assert_targets_mock_api(*a, source)) {
        return true;
    }
    let mut blocks = Vec::new();
    collect_raises_blocks(body, source, imports, &mut blocks);
    collect_checking_blocks(body, source, imports, &mut blocks);
    collect_guarded_raises(body, source, imports, &[], &mut blocks);
    if !blocks.is_empty() {
        return true;
    }
    let mut calls = Vec::new();
    collect_calls(body, &mut calls);
    if calls.iter().any(|c| call_is_library_assertion(*c, source, imports)) {
        return true;
    }
    if !in_class {
        return false;
    }
    let mut unittest = Vec::new();
    collect_unittest_asserts(&calls, true, source, &mut unittest);
    unittest.iter().any(|c| !unittest_assert_targets_mock_api(*c, source, imports))
}

/// True iff `call`'s head canonicalizes to a library assertion helper or a
/// failing call (`numpy.testing.assert_allclose`, `pytest.fail`).
fn call_is_library_assertion(call: Node<'_>, source: &[u8], imports: &ImportMap) -> bool {
    call_head_chain(call, source)
        .is_some_and(|chain| is_library_assertion_call(&canonicalize_called_name(&chain, imports)))
}

/// Collect every `with_statement` in the subtree that opens a checking
/// context manager (`pytest.warns(...)`, `pytest.deprecated_call()`) on one
/// of its items, resolved through the import map. Each block counts once.
fn collect_checking_blocks<'a>(
    node: Node<'a>,
    source: &[u8],
    imports: &ImportMap,
    out: &mut Vec<Node<'a>>,
) {
    collect_with_blocks(node, source, out, |chain| {
        is_checking_context_manager(&canonicalize_called_name(chain, imports))
    });
}

/// Collect every `with_statement` in the subtree that has at least one item
/// whose call-head chain satisfies `opens`. Each statement is collected
/// once, however many of its items match.
fn collect_with_blocks<'a>(
    node: Node<'a>,
    source: &[u8],
    out: &mut Vec<Node<'a>>,
    opens: impl Fn(&str) -> bool,
) {
    let mut withs: Vec<Node<'a>> = Vec::new();
    collect_descendants(node, "with_statement", &mut withs);
    out.extend(withs.into_iter().filter(|w| {
        with_item_calls(*w)
            .into_iter()
            .any(|call| call_head_chain(call, source).is_some_and(|chain| opens(&chain)))
    }));
}

/// Collect every `raise AssertionError` / `raise AssertionError(...)` in
/// the subtree that works as an assertion: it runs only under a condition,
/// and the error it raises can reach pytest. See [`raise_is_guarded`] for
/// what that means.
///
/// Only the built-in exception counts, resolved through the import map —
/// `builtins.AssertionError` matches, a name imported from elsewhere or
/// found in one of the `rebound` sets (the test's local bindings, the
/// module's own `def` / `class` names) does not. A helper body is scanned
/// with no such sets, so a helper that rebinds the name is still credited.
fn collect_guarded_raises<'a>(
    body: Node<'a>,
    source: &[u8],
    imports: &ImportMap,
    rebound: &[&BTreeSet<String>],
    out: &mut Vec<Node<'a>>,
) {
    let mut raises: Vec<Node<'a>> = Vec::new();
    collect_descendants(body, "raise_statement", &mut raises);
    out.extend(raises.into_iter().filter(|r| {
        raised_exception_chain(*r, source).is_some_and(|chain| {
            !rebound.iter().any(|names| names.contains(dotted_head(&chain)))
                && is_failing_exception(&canonicalize_called_name(&chain, imports))
        }) && raise_is_guarded(*r, body, source, imports)
    }));
}

/// The dotted name of the exception a `raise_statement` raises, whether it
/// names the class (`raise E`) or instantiates it (`raise E(...)`), with or
/// without a `from` cause. `None` for a bare re-raise or any other
/// expression.
fn raised_exception_chain(raise: Node<'_>, source: &[u8]) -> Option<String> {
    let cause = raise.child_by_field_name("cause").map(|c| c.id());
    let mut cursor = raise.walk();
    let raised = raise.named_children(&mut cursor).find(|n| Some(n.id()) != cause)?;
    match raised.kind() {
        "call" => call_head_chain(raised, source),
        _ => attribute_chain_text(raised, source),
    }
}

/// True iff a `raise AssertionError` inside `body` is conditional and its
/// error can reach pytest. One ancestor scan up to `body`.
///
/// Conditional means some enclosing statement decides whether it runs: an
/// `if` / `match` / loop, the body of a `try` that has `except` clauses
/// (the raise follows a statement that was expected to fail), or that `try`'s
/// `else` clause. An unconditional raise verifies nothing — the test fails
/// whatever the code under test does — and sitting in an `except` clause
/// alone is not a condition either: `except E: raise AssertionError` only
/// renames an error that would have failed the test anyway.
///
/// The error cannot reach pytest from a nested `def` / `lambda` / `class`
/// the test may never run, from a `try` body whose `except` clauses catch
/// `AssertionError`, or from inside `with contextlib.suppress(...)` or a
/// block that expects an exception (`with pytest.raises(...)`).
///
/// The check is syntactic: the condition itself is not evaluated, so
/// `if True: raise AssertionError` is credited.
fn raise_is_guarded(raise: Node<'_>, body: Node<'_>, source: &[u8], imports: &ImportMap) -> bool {
    let mut guarded = false;
    // The node one step below `current` on the path down to the raise.
    let mut below: Option<Node<'_>> = None;
    let mut current = raise;
    while let Some(parent) = current.parent() {
        if parent.id() == body.id() {
            return guarded;
        }
        match parent.kind() {
            kind if is_nested_scope_kind(kind) => return false,
            "if_statement" | "match_statement" | "for_statement" | "while_statement" => {
                guarded = true;
            }
            "with_statement"
                if with_suppresses_errors(parent, source, imports)
                    || with_expects_an_exception(parent, source, imports) =>
            {
                return false;
            }
            "try_statement" => {
                let handlers = except_clauses(parent);
                if parent.child_by_field_name("body").is_some_and(|b| b.id() == current.id()) {
                    if handlers.iter().any(|h| except_catches_assertion_error(*h, source, imports))
                    {
                        return false;
                    }
                    // Conditional only when a statement that may raise
                    // comes first; `try: raise AssertionError` always runs.
                    guarded |= !handlers.is_empty() && below.is_some_and(follows_a_statement);
                } else if current.kind() == "else_clause" {
                    guarded = true;
                }
            }
            _ => {}
        }
        below = Some(current);
        current = parent;
    }
    guarded
}

/// True iff a statement precedes `node` in its block, comments aside.
fn follows_a_statement(node: Node<'_>) -> bool {
    let mut prev = node.prev_named_sibling();
    while let Some(p) = prev {
        if p.kind() != "comment" {
            return true;
        }
        prev = p.prev_named_sibling();
    }
    false
}

/// True iff a `with_statement` is a block that expects its body to raise —
/// `pytest.raises(...)`, or a unittest `assertRaises*` context manager. An
/// `AssertionError` raised inside is consumed by the block, which already
/// counts as an assertion of its own where the parser recognises it.
fn with_expects_an_exception(with_stmt: Node<'_>, source: &[u8], imports: &ImportMap) -> bool {
    with_item_calls(with_stmt).into_iter().any(|call| {
        call_head_chain(call, source).is_some_and(|chain| {
            is_pytest_raises(&chain, imports)
                || chain.rsplit('.').next().is_some_and(|m| m.starts_with(UNITTEST_RAISES_PREFIX))
        })
    })
}

/// Prefix of the unittest context managers that expect an exception:
/// `assertRaises`, `assertRaisesRegex`.
const UNITTEST_RAISES_PREFIX: &str = "assertRaises";

/// True iff a node kind opens a scope the enclosing test may define and
/// never run.
fn is_nested_scope_kind(kind: &str) -> bool {
    matches!(kind, "function_definition" | "lambda" | "class_definition")
}

/// The `except` / `except*` clauses of a `try_statement`.
fn except_clauses(try_stmt: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = try_stmt.walk();
    let clauses = try_stmt
        .children(&mut cursor)
        .filter(|n| matches!(n.kind(), "except_clause" | "except_group_clause"))
        .collect();
    clauses
}

/// True iff an `except` clause catches `AssertionError`: a bare `except:`,
/// or one naming `AssertionError`, `Exception` or `BaseException` — alone
/// or in a tuple, with or without an `as` target. A type expression that is
/// not a plain dotted name (a call, a subscript, a starred tuple) is assumed
/// to catch, which under-credits; a plain name of any other spelling is
/// taken at its word.
fn except_catches_assertion_error(clause: Node<'_>, source: &[u8], imports: &ImportMap) -> bool {
    let mut cursor = clause.walk();
    let Some(mut types) = clause.named_children(&mut cursor).find(|n| n.kind() != "block") else {
        return true;
    };
    if types.kind() == "as_pattern" {
        match types.named_child(0) {
            Some(inner) => types = inner,
            None => return true,
        }
    }
    let catches = |node: Node<'_>| {
        attribute_chain_text(node, source).is_none_or(|chain| {
            catches_failing_exception(&canonicalize_called_name(&chain, imports))
        })
    };
    if matches!(types.kind(), "tuple" | "parenthesized_expression") {
        return any_named_child(types, catches);
    }
    catches(types)
}

/// The context-manager calls a `with_statement` opens, one per item,
/// unwrapping `as` targets and redundant parentheses: `with a(), b() as x:`
/// yields `a()` and `b()`, and `with (a()):` yields `a()`.
fn with_item_calls(with_stmt: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = with_stmt.walk();
    let Some(clause) = with_stmt.children(&mut cursor).find(|c| c.kind() == "with_clause") else {
        return Vec::new();
    };
    let mut item_cursor = clause.walk();
    let calls = clause
        .named_children(&mut item_cursor)
        .filter(|item| item.kind() == "with_item")
        .filter_map(|item| item.child_by_field_name("value"))
        .map(|value| match value.kind() {
            "as_pattern" => value.named_child(0).unwrap_or(value),
            _ => value,
        })
        .map(|mut value| {
            while value.kind() == "parenthesized_expression" {
                let Some(inner) = value.named_child(0) else { break };
                value = inner;
            }
            value
        })
        .filter(|value| value.kind() == "call")
        .collect();
    calls
}

/// True iff `call` invokes a same-file helper that verifies: a bare name
/// bound to a verifying module-level function (and not rebound locally —
/// see [`locally_bound_names`]), or `self.<name>` for a verifying method of
/// the enclosing class or a same-file base (see [`resolved_methods`]).
fn call_is_same_file_helper(
    call: Node<'_>,
    source: &[u8],
    class: ClassContext<'_>,
    local_names: &BTreeSet<String>,
) -> bool {
    let Some(chain) = call_head_chain(call, source) else {
        return false;
    };
    match chain.strip_prefix("self.") {
        Some(method) => class.method_helpers.contains(method),
        None => class.module_helpers.contains(&chain) && !local_names.contains(&chain),
    }
}

/// Names a test function binds for itself, which shadow any module-level
/// or imported name of the same spelling: its parameters (`self`
/// included), and every identifier its body binds — assignment, `for`,
/// `with … as` / `except … as` and walrus targets, and nested `def` /
/// `class` names.
fn locally_bound_names(func: Node<'_>, source: &[u8]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if let Some(params) = func.child_by_field_name("parameters") {
        let mut cursor = params.walk();
        for param in params.named_children(&mut cursor) {
            if let Some(name) = parameter_name(param, source) {
                names.insert(name.to_string());
            }
        }
    }
    let Some(body) = func.child_by_field_name("body") else {
        return names;
    };
    for (kind, field) in [
        ("assignment", "left"),
        ("for_statement", "left"),
        ("named_expression", "name"),
        ("as_pattern", "alias"),
        ("function_definition", "name"),
        ("class_definition", "name"),
    ] {
        let mut nodes = Vec::new();
        collect_descendants(body, kind, &mut nodes);
        for node in nodes {
            if let Some(target) = node.child_by_field_name(field) {
                collect_bound_identifiers(target, source, &mut names);
            }
        }
    }
    names
}

/// Every identifier a binding target binds: `x`, `a, b`, `(a, [b, c])`, an
/// `as` target. Attribute and subscript targets (`self.x = …`) bind no
/// local name and are skipped.
fn collect_bound_identifiers(target: Node<'_>, source: &[u8], out: &mut BTreeSet<String>) {
    match target.kind() {
        "identifier" => {
            if let Ok(name) = target.utf8_text(source) {
                out.insert(name.to_string());
            }
        }
        "pattern_list" | "tuple_pattern" | "list_pattern" | "as_pattern_target"
        | "list_splat_pattern" => {
            let mut cursor = target.walk();
            for child in target.named_children(&mut cursor) {
                collect_bound_identifiers(child, source, out);
            }
        }
        _ => {}
    }
}

/// Names of every module-level `def` and `class`, decorated or not.
fn module_level_names(module: Node<'_>, source: &[u8]) -> BTreeSet<String> {
    let mut cursor = module.walk();
    let names = module
        .children(&mut cursor)
        .filter_map(|child| match child.kind() {
            "decorated_definition" => child.child_by_field_name("definition"),
            _ => Some(child),
        })
        .filter(|def| matches!(def.kind(), "function_definition" | "class_definition"))
        .filter_map(|def| node_name(def, source).map(String::from))
        .collect();
    names
}

/// True iff `node` sits inside a `def`, `lambda` or `class` nested in the
/// test body — code the test may define and never run. Scans ancestors up
/// to `body`.
fn is_in_nested_scope(node: Node<'_>, body: Node<'_>) -> bool {
    let mut current = node;
    while let Some(parent) = current.parent() {
        if parent.id() == body.id() {
            return false;
        }
        if is_nested_scope_kind(parent.kind()) {
            return true;
        }
        current = parent;
    }
    false
}

/// Lifecycle hooks that run before a test method and therefore install
/// doubles on its behalf. `unittest`'s `setUp` / `setUpClass` and pytest's
/// xunit-style `setup_method` / `setup_class`; `conftest.py` fixtures are
/// out of reach of a single-file parser.
const SETUP_METHODS: &[&str] = &["setUp", "setUpClass", "setup_method", "setup_class"];

/// Names the setup hooks a test of `mro[0]` runs replace with a test
/// double: the targets of any patch-shaped call
/// (`self.patcher = patch("a.b"); self.patcher.start()`). Each hook name
/// resolves to its nearest definition in `mro`; the walk continues to the
/// next definition up only while the current one calls
/// `super().<hook>(...)`, since an override that does not hides the base's.
fn setup_hook_doubles(
    mro: &[ModuleClass<'_>],
    source: &[u8],
    imports: &ImportMap,
) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for hook in SETUP_METHODS {
        for class in mro {
            let Some(func) = class_method(*class, hook, source) else {
                continue;
            };
            let Some(hook_body) = func.child_by_field_name("body") else {
                break;
            };
            let mut calls: Vec<Node<'_>> = Vec::new();
            collect_calls(hook_body, &mut calls);
            names.extend(patch_call_targets(&calls, source, imports));
            if !calls.iter().any(|call| is_super_call_of(*call, hook, source)) {
                break;
            }
        }
    }
    names
}

/// The definition `name` is bound to in `class`'s own body — the last one,
/// as Python rebinds it.
fn class_method<'t>(class: ModuleClass<'t>, name: &str, source: &[u8]) -> Option<Node<'t>> {
    let body = class.node.child_by_field_name("body")?;
    direct_function_defs(body).into_iter().rev().find(|func| node_name(*func, source) == Some(name))
}

/// True iff `call` is `super().<method>(...)` (with or without arguments
/// to `super`).
fn is_super_call_of(call: Node<'_>, method: &str, source: &[u8]) -> bool {
    let Some(function) = call.child_by_field_name("function").filter(|f| f.kind() == "attribute")
    else {
        return false;
    };
    let attr_matches = function
        .child_by_field_name("attribute")
        .and_then(|attr| attr.utf8_text(source).ok())
        .is_some_and(|attr| attr == method);
    let on_super = function
        .child_by_field_name("object")
        .filter(|object| object.kind() == "call")
        .and_then(|object| object.child_by_field_name("function"))
        .and_then(|head| head.utf8_text(source).ok())
        .is_some_and(|head| head == "super");
    attr_matches && on_super
}

/// Push one record if the `function_definition` is a `test_*`. When the
/// function is wrapped by a `decorated_definition`, `decorated` carries
/// that wrapper so decorator counts can be extracted.
fn try_collect_test_function(
    func: Node<'_>,
    decorated: Option<Node<'_>>,
    file: FileCtx<'_>,
    class: ClassContext<'_>,
    out: &mut ParsedFile,
) {
    if let Some(name) = node_name(func, file.source) {
        if name.starts_with(class.test_prefix) {
            let record = build_record(func, decorated, name, file, class);
            out.requested_fixtures.insert(
                record.nodeid.clone(),
                parametrize::requested_fixtures(func, decorated, file.source),
            );
            out.mock_construction_count =
                out.mock_construction_count.saturating_add(record.mock_construction_count);
            out.patch_decorator_count =
                out.patch_decorator_count.saturating_add(record.patch_decorator_count);
            // `stubs_count` is per-test (lives on `TestRecord`); the file
            // aggregate is just the sum of the per-test counts. Mirrors the
            // `patch_decorator_count` aggregation above.
            out.stubs_count = out.stubs_count.saturating_add(record.stubs_count);
            out.test_functions.push(record);
        }
    }
}

/// Extract the identifier text from a node's `name` field — works for
/// both `function_definition` and `class_definition`.
fn node_name<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    let name_node = node.child_by_field_name("name")?;
    name_node.utf8_text(source).ok()
}

/// Build a [`TestRecord`] from a `function_definition` node plus the
/// surrounding `decorated_definition` (if any).
fn build_record(
    func: Node<'_>,
    decorated: Option<Node<'_>>,
    name: &str,
    file: FileCtx<'_>,
    class: ClassContext<'_>,
) -> TestRecord {
    let FileCtx { source, file_path, imports, .. } = file;
    // tree-sitter rows are zero-indexed `usize`. On every supported target
    // `usize` is at most 64 bits, so the cast is exact; `saturating_add`
    // converts to a 1-indexed line number without surfacing a bogus
    // sentinel value at the theoretical `u64::MAX` boundary.
    let row = func.start_position().row as u64;
    let line = row.saturating_add(1);

    let body = func.child_by_field_name("body");

    let mut calls: Vec<Node<'_>> = Vec::new();
    if let Some(body_node) = body {
        collect_calls(body_node, &mut calls);
    }
    let local_names = locally_bound_names(func, source);
    let tally = tally_assertions(body, &calls, class, &local_names, source, imports);
    let only_asserts_on_mock = tally.assertion_count > 0
        && tally.mock_assertion_count == tally.assertion_count
        && tally.helper_assertion_count == 0;

    // Each call head resolved once to its Mock-API name, if it has one.
    let mock_api_heads: Vec<String> = calls
        .iter()
        .filter(|c| !call_head_is_local(**c, source, &local_names, class.module_names))
        .filter_map(|c| mock_api_call_name(*c, source, imports))
        .collect();
    let mock_construction_count =
        mock_api_heads.iter().filter(|h| is_mock_construction_call(h)).count() as u64;

    // Fixture-driven stub call sites in this test's body. Walks the same
    // `calls` vector — no extra tree walk.
    let stub_heads: Vec<String> = calls
        .iter()
        .filter_map(|c| call_head_chain(*c, source))
        .filter(|h| is_stub_call_head(h))
        .collect();
    let stubs_count = stub_heads.len() as u64;

    // Patches installed in the body rather than by a decorator. Each one is
    // also a construction (`with patch(...)`) or a stub (`mocker.patch(...)`)
    // above; this count exists so the patch term can score them, not to be
    // summed with those.
    let patch_call_count = (mock_api_heads.iter().filter(|h| is_patch_call(h)).count()
        + stub_heads.iter().filter(|h| is_mocker_patch_head(h)).count())
        as u64;

    let called_names = called_names_for_test(&calls, source);

    // Verification the body performs outside this process. Walks the same
    // `calls` vector as the counts above — no extra tree walk. Names the
    // test replaced with a double are excluded: checking a double's exit
    // status is not evidence.
    let shadowed = shadowed_names(func, decorated, &calls, source, imports, class.shadows);
    let verification_sites = external_verification_sites(&calls, body, source, imports, &shadowed);
    let external_verification_count = verification_sites.len() as u64;

    let patch_decorator_count = decorated.map_or(0, |d| count_patch_decorators(d, source, imports));

    let setup_to_assertion_ratio =
        compute_setup_to_assertion_ratio(func, body, &tally.sites, &verification_sites);

    let nodeid = match class.prefix {
        Some(cls) => format!("{}::{}::{}", file_path.display(), cls, name),
        None => format!("{}::{}", file_path.display(), name),
    };

    // Fingerprint the decorated definition when there is one: a changed
    // `@pytest.mark.parametrize` case list changes what the test does just as
    // much as a changed body does, and an acceptance recorded against the old
    // shape should lapse. `nodeid` is built above so the warn path can name
    // the test.
    let source_node = decorated.unwrap_or(func);
    let fingerprint = match source_node.utf8_text(source) {
        Ok(content) => Some(fingerprint(content)),
        // Unreachable today — `source` came from `read_to_string`. Emitting
        // `None` rather than hashing the empty string matters anyway: every
        // affected test would otherwise share one fingerprint that a
        // baseline could pin and that no edit would ever move.
        Err(err) => {
            tracing::warn!(
                nodeid = %nodeid,
                error = %err,
                "test source is not valid UTF-8; emitting a null fingerprint"
            );
            None
        }
    };

    TestRecord {
        nodeid,
        file: file_path.to_path_buf(),
        line,
        assertion_count: tally.assertion_count,
        only_asserts_on_mock,
        mock_assertion_count: tally.mock_assertion_count,
        patch_decorator_count,
        patch_call_count,
        mock_construction_count,
        stubs_count,
        setup_to_assertion_ratio,
        external_verification_count,
        helper_assertion_count: tally.helper_assertion_count,
        called_names,
        smell_hits: Vec::new(),
        suspicion_score: 0.0,
        fingerprint,
        accepted_signals: Vec::new(),
        static_case_count: parametrize::combine(
            class.case_factor,
            parametrize::decorators_factor(
                decorated,
                source,
                parametrize::Scope { consts: file.consts, shadowed: class.class_bindings },
            ),
        ),
    }
}

/// The assertion sites of one test body, classified.
struct AssertionTally<'a> {
    /// Syntactic assertion sites: `assert` statements, raises blocks,
    /// `self.assertXxx(...)` calls, bare mock `assert_*` statements.
    assertion_count: u64,
    /// The subset of `assertion_count` that targets the Mock API.
    mock_assertion_count: u64,
    /// Verification delegated to a helper call or checking `with` block.
    helper_assertion_count: u64,
    /// Every site that counts toward `setup_to_assertion_ratio`: all of the
    /// above except `self.assertXxx(...)` calls.
    sites: Vec<Node<'a>>,
}

/// Collect and classify every assertion site in a test body.
///
/// Four kinds of syntactic site, each counted once:
/// * `assert` statements — mock-targeting when the asserted expression
///   reads a Mock-API attribute;
/// * `with pytest.raises(...)` blocks — never mock-targeting;
/// * `self.assertXxx(...)` calls inside a class — mock-targeting when every
///   non-literal argument reads a Mock-API attribute;
/// * bare `m.assert_*(...)` statements — always mock-targeting.
///
/// Plus helper sites, kept out of `assertion_count`: library assertion
/// calls, checking `with` blocks, guarded `raise AssertionError`
/// statements, and same-file helpers that themselves assert. Each is a
/// non-mock assertion.
fn tally_assertions<'a>(
    body: Option<Node<'a>>,
    calls: &[Node<'a>],
    class: ClassContext<'_>,
    local_names: &BTreeSet<String>,
    source: &[u8],
    imports: &ImportMap,
) -> AssertionTally<'a> {
    let mut asserts: Vec<Node<'a>> = Vec::new();
    let mut raises_blocks: Vec<Node<'a>> = Vec::new();
    let mut checking_blocks: Vec<Node<'a>> = Vec::new();
    let mut guarded_raises: Vec<Node<'a>> = Vec::new();
    if let Some(body_node) = body {
        collect_asserts(body_node, &mut asserts);
        collect_raises_blocks(body_node, source, imports, &mut raises_blocks);
        collect_checking_blocks(body_node, source, imports, &mut checking_blocks);
        let rebound = [local_names, class.module_names];
        collect_guarded_raises(body_node, source, imports, &rebound, &mut guarded_raises);
        // A `with` that opens both a raises and a checking context manager
        // is one assertion site, credited as the raises block.
        checking_blocks.retain(|c| !raises_blocks.iter().any(|r| r.id() == c.id()));
    }
    // Both reuse the body's `calls` vector instead of rewalking the tree.
    let mut unittest_asserts: Vec<Node<'a>> = Vec::new();
    collect_unittest_asserts(calls, class.prefix.is_some(), source, &mut unittest_asserts);
    let mut bare_mock_asserts: Vec<Node<'a>> = Vec::new();
    collect_bare_mock_asserts(calls, source, &mut bare_mock_asserts);

    let assertion_count =
        (asserts.len() + raises_blocks.len() + unittest_asserts.len() + bare_mock_asserts.len())
            as u64;
    let mock_assertion_count =
        (asserts.iter().filter(|a| assert_targets_mock_api(**a, source)).count()
            + unittest_asserts
                .iter()
                .filter(|c| unittest_assert_targets_mock_api(**c, source, imports))
                .count()
            + bare_mock_asserts.len()) as u64;

    // A helper site inside a nested `def` / `lambda` may never run, so it
    // is not credited — the same rule external verification follows.
    let helper_sites: Vec<Node<'a>> = calls
        .iter()
        .copied()
        .filter(|c| {
            call_is_library_assertion(*c, source, imports)
                || call_is_same_file_helper(*c, source, class, local_names)
        })
        .chain(checking_blocks)
        .filter(|site| body.is_none_or(|b| !is_in_nested_scope(*site, b)))
        // Already vetted for scope and reachability by the collector.
        .chain(guarded_raises)
        .collect();
    let helper_assertion_count = helper_sites.len() as u64;

    let sites = asserts
        .into_iter()
        .chain(raises_blocks)
        .chain(bare_mock_asserts)
        .chain(helper_sites)
        .collect();
    AssertionTally { assertion_count, mock_assertion_count, helper_assertion_count, sites }
}

/// Compute `setup_to_assertion_ratio` per the locked Run 3 definition,
/// extended to treat `with pytest.raises(...)` blocks, bare Mock-API
/// assertion calls and assertion-helper sites as effective assertions.
///
/// With at least one effective assertion (assert statement, raises block,
/// bare `m.assert_*(...)` call or helper site):
///   `(first_effective_row - def_row) / effective_count`
///
/// With zero effective assertions but at least one external-verification
/// call site (see [`crate::verification`]), that call site takes the place
/// of the first assertion:
///   `(first_verification_row - def_row) / verification_count`
///
/// With neither:
///   `(last_body_row - def_row) / 1`
///
/// Row deltas are taken from tree-sitter `start_position().row` (0-indexed);
/// only the delta matters, so the index base is irrelevant.
fn compute_setup_to_assertion_ratio(
    func: Node<'_>,
    body: Option<Node<'_>>,
    assertion_sites: &[Node<'_>],
    verification_sites: &[Node<'_>],
) -> f64 {
    let def_row = func.start_position().row;
    let first_row = assertion_sites.iter().map(|n| n.start_position().row).min();
    if let Some(first) = first_row {
        let delta = first.saturating_sub(def_row) as f64;
        let denom = assertion_sites.len().max(1) as f64;
        return delta / denom;
    }
    // No local assertion, but the body checks a child process: the body is
    // not "all setup and no verification", so the body-height fallback below
    // would overstate it. Measure to the first verification call site
    // instead, exactly as the assert branch does.
    let first_verification = verification_sites.iter().map(|n| n.start_position().row).min();
    if let Some(first) = first_verification {
        let delta = first.saturating_sub(def_row) as f64;
        let denom = verification_sites.len().max(1) as f64;
        return delta / denom;
    }
    // Zero-assert fallback: body height, divided by 1. "Last body row" is
    // the start row of the body's last named statement — this is the row
    // index a human would point at as "the last line of the function body".
    let Some(body_node) = body else {
        return 0.0;
    };
    let last_body_row = last_named_child_row(body_node).unwrap_or(def_row);
    last_body_row.saturating_sub(def_row) as f64
}

/// Select the call sites in `calls` that verify an outcome outside this
/// process, in source order.
///
/// Three shapes qualify, and only these (see [`crate::verification`] for
/// why the inference stops here):
///
/// * a call canonicalizing to `subprocess.check_call` / `check_output`,
///   which raise on a non-zero exit status unconditionally;
/// * a call canonicalizing to `subprocess.run` that passes `check=True`;
/// * `<receiver>.check_returncode()`, the explicit check on a
///   `CompletedProcess`.
///
/// Call heads are canonicalized through the file's import map first, so
/// aliases (`import subprocess as sp`, `from subprocess import run as r`)
/// resolve. Three things are rejected, all so the count never credits
/// evidence the test manufactured or never runs:
///
/// * a call whose name the test replaced with a double (`@patch`,
///   `monkeypatch.setattr`, a fixture parameter shadowing the module) —
///   a double never exits non-zero, so checking it proves nothing;
/// * a call nested inside a `def` or `lambda` in the body, which the test
///   may never invoke;
/// * a head that does not resolve (`from subprocess import *`), matched as
///   written and therefore missed.
///
/// The last two are silent under-counts, which is the safe direction for a
/// signal that suppresses another one.
fn external_verification_sites<'a>(
    calls: &[Node<'a>],
    body: Option<Node<'_>>,
    source: &[u8],
    imports: &ImportMap,
    shadowed: &BTreeSet<String>,
) -> Vec<Node<'a>> {
    calls
        .iter()
        .copied()
        .filter(|call| {
            let Some(chain) = call_head_chain(*call, source) else {
                return false;
            };
            if verification_is_unreliable(*call, body, source, imports)
                || head_is_shadowed(&chain, shadowed)
            {
                return false;
            }
            if is_returncode_check(&chain) {
                // A `CompletedProcess` can only come from a subprocess call,
                // so if the test replaced that boundary the receiver is a
                // double and checking it is vacuous. The receiver itself is
                // a local name, which `head_is_shadowed` above only catches
                // when it was assigned from something the test replaced.
                return !subprocess_boundary_shadowed(shadowed);
            }
            let canonical = canonicalize_called_name(&chain, imports);
            if is_shadowed(&canonical, shadowed) {
                return false;
            }
            is_checked_subprocess_call(&canonical)
                || (is_checkable_subprocess_call(&canonical)
                    && call_passes_check_true(*call, source))
        })
        .collect()
}

/// True iff `name` is, or lives under, a name the test replaced.
/// `subprocess` shadows `subprocess.run`; `subprocess.run` shadows itself.
fn is_shadowed(name: &str, shadowed: &BTreeSet<String>) -> bool {
    shadowed.iter().any(|s| is_at_or_under(name, s))
}

/// True iff the test replaced the `subprocess` module or any name under it.
fn subprocess_boundary_shadowed(shadowed: &BTreeSet<String>) -> bool {
    shadowed.iter().any(|s| is_subprocess_name(s))
}

/// True iff the head segment of a raw call chain is a shadowed name. Checked
/// before canonicalization so a parameter binding (`def test(subprocess)`)
/// wins over the module the file imported under the same name.
fn head_is_shadowed(chain: &str, shadowed: &BTreeSet<String>) -> bool {
    shadowed.contains(dotted_head(chain))
}

/// True iff `call` sits somewhere the test cannot rely on its failure:
///
/// * inside a `def`, `lambda` or generator expression nested in the body,
///   which the test may define and never invoke;
/// * inside a `try` block that has an `except` clause, which may swallow
///   the `CalledProcessError` the whole signal rests on — or inside the
///   `except` clause itself, which only runs on the error path;
/// * inside `with contextlib.suppress(...)`, which discards it outright.
///
/// One ancestor scan up to `body`; a missing body is treated as reliable,
/// matching how the other per-test counts degrade on a bodyless function.
fn verification_is_unreliable(
    call: Node<'_>,
    body: Option<Node<'_>>,
    source: &[u8],
    imports: &ImportMap,
) -> bool {
    let Some(body_node) = body else {
        return false;
    };
    let mut current = call;
    while let Some(parent) = current.parent() {
        if parent.id() == body_node.id() {
            return false;
        }
        if matches!(
            parent.kind(),
            "function_definition" | "lambda" | "generator_expression" | "except_clause"
        ) {
            return true;
        }
        if parent.kind() == "try_statement" && try_guards_child(parent, current) {
            return true;
        }
        if parent.kind() == "with_statement" && with_suppresses_errors(parent, source, imports) {
            return true;
        }
        current = parent;
    }
    false
}

/// True iff a `with_statement` opens `contextlib.suppress(...)` on one of
/// its own items.
///
/// Scoped to the statement's single `with_clause`, never a subtree walk: an
/// unrelated `with contextlib.suppress(...)` further down the same block
/// must not disarm evidence that sits above it.
fn with_suppresses_errors(with_stmt: Node<'_>, source: &[u8], imports: &ImportMap) -> bool {
    let mut cursor = with_stmt.walk();
    let Some(clause) = with_stmt.children(&mut cursor).find(|c| c.kind() == "with_clause") else {
        return false;
    };
    let mut item_cursor = clause.walk();
    let suppresses = clause
        .named_children(&mut item_cursor)
        .filter(|item| item.kind() == "with_item")
        .any(|item| {
            item.child_by_field_name("value")
                .filter(|value| value.kind() == "call")
                .and_then(|value| call_head_chain(value, source))
                .is_some_and(|chain| {
                    is_suppress_context_manager(&canonicalize_called_name(&chain, imports))
                })
        });
    // Bound rather than returned directly: the iterator borrows `item_cursor`.
    suppresses
}

/// True iff `child` is the guarded block of a `try_statement` that has an
/// `except` clause. A `try`/`finally` with no `except` swallows nothing, so
/// verification inside it still propagates.
fn try_guards_child(try_stmt: Node<'_>, child: Node<'_>) -> bool {
    if try_stmt.child_by_field_name("body").is_none_or(|b| b.id() != child.id()) {
        return false;
    }
    !except_clauses(try_stmt).is_empty()
}

/// Names this test replaced with a test double, canonicalized through the
/// import map where they are dotted.
///
/// Three sources, matching how a pytest test installs a double:
///
/// * the target of a `@patch`-shaped decorator — `@patch("subprocess.run")`;
/// * the target of a patch-shaped call in the body — `patch("a.b")` as a
///   context manager, `mocker.patch("a.b")`, and the two-argument form
///   `patch.object(mod, "attr")` / `monkeypatch.setattr(mod, "attr", …)`;
/// * the test's own parameter names, which shadow anything the module
///   imported under the same name (a `subprocess` fixture, say).
fn shadowed_names(
    func: Node<'_>,
    decorated: Option<Node<'_>>,
    calls: &[Node<'_>],
    source: &[u8],
    imports: &ImportMap,
    class_shadows: &BTreeSet<String>,
) -> BTreeSet<String> {
    // Seeded with what the enclosing class installed for every method: a
    // class-level `@patch`, or a patcher started in `setUp`.
    let mut names = class_shadows.clone();

    if let Some(params) = func.child_by_field_name("parameters") {
        let mut cursor = params.walk();
        for param in params.named_children(&mut cursor) {
            if let Some(name) = parameter_name(param, source) {
                // `self` binds the test instance, never a double, and every
                // other consumer of a call chain already special-cases it.
                if name == "self" {
                    continue;
                }
                names.insert(name.to_string());
            }
        }
    }

    if let Some(decorated_node) = decorated {
        names.extend(decorator_patch_targets(decorated_node, source, imports));
    }

    names.extend(patch_call_targets(calls, source, imports));

    // Last, because it reads the set built above: a local bound to a mock
    // constructor — or to anything already shadowed — is itself a double.
    // This is what disqualifies `completed = MagicMock()` followed by
    // `completed.check_returncode()`.
    if let Some(body) = func.child_by_field_name("body") {
        for (target, value) in double_bindings(body) {
            if binds_a_double(value, source, imports, &names) {
                if let Ok(name) = target.utf8_text(source) {
                    names.insert(name.to_string());
                }
            }
        }
    }

    names
}

/// Every `(bound_identifier, call_expression)` pair in a test body, across
/// the binding forms that can put a test double in a local:
/// `m = Mock()`, `with patch(...) as m:`, and `(m := Mock())`. Tuple
/// assignments are zipped positionally when both sides have equal arity.
fn double_bindings<'a>(body: Node<'a>) -> Vec<(Node<'a>, Node<'a>)> {
    let mut pairs = Vec::new();

    let mut assignments: Vec<Node<'a>> = Vec::new();
    collect_descendants(body, "assignment", &mut assignments);
    for assignment in assignments {
        let (Some(target), Some(value)) =
            (assignment.child_by_field_name("left"), assignment.child_by_field_name("right"))
        else {
            continue;
        };
        if target.kind() == "identifier" {
            if value.kind() == "call" {
                pairs.push((target, value));
            }
            continue;
        }
        pairs.extend(zip_tuple_binding(target, value));
    }

    let mut named: Vec<Node<'a>> = Vec::new();
    collect_descendants(body, "named_expression", &mut named);
    for expr in named {
        if let (Some(target), Some(value)) =
            (expr.child_by_field_name("name"), expr.child_by_field_name("value"))
        {
            if target.kind() == "identifier" && value.kind() == "call" {
                pairs.push((target, value));
            }
        }
    }

    let mut items: Vec<Node<'a>> = Vec::new();
    collect_descendants(body, "with_item", &mut items);
    for item in items {
        // `with patch(...) as m:` parses the item value as an `as_pattern`
        // whose first child is the call and whose `alias` field is the name.
        let Some(pattern) = item.named_child(0).filter(|v| v.kind() == "as_pattern") else {
            continue;
        };
        let (Some(value), Some(alias)) =
            (pattern.named_child(0), pattern.child_by_field_name("alias"))
        else {
            continue;
        };
        let target = if alias.kind() == "identifier" { Some(alias) } else { alias.named_child(0) };
        if let Some(target) = target.filter(|t| t.kind() == "identifier") {
            if value.kind() == "call" {
                pairs.push((target, value));
            }
        }
    }

    pairs
}

/// Zip a tuple assignment positionally: `a, m = 1, Mock()` binds `m` to the
/// second value. Mismatched arities bind nothing — a starred target or an
/// unpacked call makes the correspondence unknowable.
fn zip_tuple_binding<'a>(target: Node<'a>, value: Node<'a>) -> Vec<(Node<'a>, Node<'a>)> {
    if !matches!(target.kind(), "pattern_list" | "tuple_pattern")
        || !matches!(value.kind(), "expression_list" | "tuple")
    {
        return Vec::new();
    }
    let mut target_cursor = target.walk();
    let targets: Vec<Node<'a>> = target.named_children(&mut target_cursor).collect();
    let mut value_cursor = value.walk();
    let values: Vec<Node<'a>> = value.named_children(&mut value_cursor).collect();
    if targets.len() != values.len() {
        return Vec::new();
    }
    targets
        .into_iter()
        .zip(values)
        .filter(|(t, v)| t.kind() == "identifier" && v.kind() == "call")
        .collect()
}

/// Targets of every `@patch`-shaped decorator on a `decorated_definition`.
///
/// Matched with the same predicate as [`patch_call_targets`], which is
/// broader than the one `count_patch_decorators` uses: it also catches
/// `@unittest.mock.patch.object(...)`, which that counter misses (a
/// pre-existing gap in a scored field, left alone here). Deliberate — a
/// shadow that is too wide costs a missed piece of evidence, while one that
/// is too narrow credits a test double.
fn decorator_patch_targets(decorated: Node<'_>, source: &[u8], imports: &ImportMap) -> Vec<String> {
    let mut targets = Vec::new();
    for decorator in decorator_nodes(decorated) {
        let Some(target) = decorator_target(decorator) else {
            continue;
        };
        if !attribute_chain_text(target, source).is_some_and(|c| head_patches_a_name(&c)) {
            continue;
        }
        // `decorator_target` unwraps `@patch("a.b")` to the `patch`
        // expression; the arguments hang off its parent call node.
        if let Some(call) = target.parent().filter(|p| p.kind() == "call") {
            targets.extend(patched_target(call, source, imports));
        }
    }
    targets
}

/// Targets of every patch-shaped call in `calls`.
fn patch_call_targets(calls: &[Node<'_>], source: &[u8], imports: &ImportMap) -> Vec<String> {
    calls
        .iter()
        .filter(|call| call_head_chain(**call, source).is_some_and(|h| head_patches_a_name(&h)))
        .flat_map(|call| patched_target(*call, source, imports))
        .collect()
}

/// True iff the call on the right-hand side of an assignment yields a test
/// double: a Mock-API constructor, or a call to a name the test replaced.
fn binds_a_double(
    call: Node<'_>,
    source: &[u8],
    imports: &ImportMap,
    shadowed: &BTreeSet<String>,
) -> bool {
    call_head_chain(call, source).is_some_and(|chain| {
        // `chain_constructs_a_mock`, not `call_head_is_mock_constructor`:
        // `mock.MagicMock()` must count here even though it deliberately
        // does not count toward `mock_construction_count`.
        chain_constructs_a_mock(&chain)
            || head_is_shadowed(&chain, shadowed)
            || is_shadowed(&canonicalize_called_name(&chain, imports), shadowed)
    })
}

/// Every `decorator` child of a `decorated_definition`, in source order.
/// Shared by the two predicates that classify decorators.
fn decorator_nodes(decorated: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = decorated.walk();
    decorated.children(&mut cursor).filter(|c| c.kind() == "decorator").collect()
}

/// Extract the identifier bound by one parameter node, across the shapes
/// tree-sitter emits (`x`, `x: T`, `x=1`, `*args`, `**kwargs`).
fn parameter_name<'a>(param: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    match param.kind() {
        "identifier" => param.utf8_text(source).ok(),
        "typed_parameter" | "list_splat_pattern" | "dictionary_splat_pattern" => {
            param.named_child(0).and_then(|n| parameter_name(n, source))
        }
        "default_parameter" | "typed_default_parameter" => {
            param.child_by_field_name("name").and_then(|n| parameter_name(n, source))
        }
        _ => None,
    }
}

/// True iff a dotted call-head installs a double at a named target: any
/// chain carrying a whole `patch` segment (`patch`, `mock.patch`,
/// `patch.object`, `mocker.patch.dict`), or `monkeypatch.setattr`.
///
/// Segment equality, not a substring match: `helpers.patch_config` binds
/// nothing and must not shadow anything. An unrelated `.patch` — an HTTP
/// client's `requests.patch(url)` — is indistinguishable from `mock.patch`
/// by shape and does contribute its first argument to the shadow set; that
/// entry is inert, since nothing it can name is at or under `subprocess`.
fn head_patches_a_name(head: &str) -> bool {
    head == "monkeypatch.setattr" || head.split('.').any(|segment| segment == "patch")
}

/// Read the target name(s) out of a patch-shaped call.
///
/// `patch("a.b")` names `a.b` directly. `patch.object(mod, "attr")` and
/// `monkeypatch.setattr(mod, "attr", …)` name the attribute relative to a
/// first argument that is itself a dotted name. A first argument that is
/// neither — `patch(some_variable)` — is treated as a receiver expression
/// and shadows the variable's own name, which is usually nothing useful: a
/// computed target is a known miss, and the call site keeps whatever
/// evidence it had.
fn patched_target(call: Node<'_>, source: &[u8], imports: &ImportMap) -> Vec<String> {
    let Some(args) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let positional: Vec<Node<'_>> = {
        let mut cursor = args.walk();
        args.named_children(&mut cursor).filter(|a| a.kind() != "keyword_argument").collect()
    };
    let Some(first) = positional.first() else {
        return Vec::new();
    };
    if let Some(literal) = string_literal_text(*first, source) {
        return vec![canonicalize_called_name(literal, imports)];
    }
    let Some(receiver) = attribute_chain_text(*first, source) else {
        return Vec::new();
    };
    let attr = positional.get(1).and_then(|n| string_literal_text(*n, source));
    let canonical_receiver = canonicalize_called_name(&receiver, imports);
    match attr {
        Some(name) => vec![format!("{canonical_receiver}.{name}")],
        // `patch.object(mod)` is not a shape that patches one attribute;
        // shadow the whole receiver rather than guess.
        None => vec![canonical_receiver],
    }
}

/// Text inside a Python string literal, without its quotes. Returns `None`
/// for f-strings and any other non-plain string node.
fn string_literal_text<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    if node.kind() != "string" {
        return None;
    }
    let mut cursor = node.walk();
    let content: Vec<Node<'_>> =
        node.named_children(&mut cursor).filter(|c| c.kind() == "string_content").collect();
    match content.as_slice() {
        [single] => single.utf8_text(source).ok(),
        _ => None,
    }
}

/// True iff the call passes the literal `check=True` keyword argument.
///
/// Only the `True` literal counts: `check=strict` may well be true at
/// runtime, but a static reader cannot know that, and the whole point of
/// the signal is that the failure path is provable from the source.
fn call_passes_check_true(call: Node<'_>, source: &[u8]) -> bool {
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    let found = args.named_children(&mut cursor).any(|arg| {
        if arg.kind() != "keyword_argument" {
            return false;
        }
        let name = arg.child_by_field_name("name").and_then(|n| n.utf8_text(source).ok());
        let value = arg.child_by_field_name("value").and_then(|n| n.utf8_text(source).ok());
        name == Some(CHECK_KEYWORD) && value == Some(TRUE_LITERAL)
    });
    // Bound rather than returned directly: the iterator borrows `cursor`,
    // which must outlive it.
    found
}

/// Return the `start_position().row` of the last named child of `node`,
/// or `None` if the node has no named children.
fn last_named_child_row(node: Node<'_>) -> Option<usize> {
    // Walk via cursor and track the last named child we see.
    let mut cursor = node.walk();
    let mut last: Option<Node<'_>> = None;
    for child in node.named_children(&mut cursor) {
        last = Some(child);
    }
    last.map(|n| n.start_position().row)
}

/// The Mock-API name a call's head resolves to, for matching against
/// [`crate::mock_api`]'s canonical sets: the head chain canonicalized
/// through the file's import map when its head is bound
/// (`mock.Mock` → `unittest.mock.Mock` under `from unittest import mock`),
/// or qualified with the stdlib module when the head is an unbound
/// Mock-API export (`Mock` under a star import). `None` when the head is an
/// unbound name of anything else — `factory.Mock`, a local `mock`.
fn mock_api_call_name(call: Node<'_>, source: &[u8], imports: &ImportMap) -> Option<String> {
    let chain = call_head_chain(call, source)?;
    resolve_mock_api_chain(&chain, imports)
}

/// True iff a call's head names something the test file binds itself — a
/// local of the test or a module-level `def` / `class` — so it is not the
/// Mock API whatever it is called (`def test(patch): patch(...)`).
fn call_head_is_local(
    call: Node<'_>,
    source: &[u8],
    local_names: &BTreeSet<String>,
    module_names: &BTreeSet<String>,
) -> bool {
    call_head_chain(call, source).is_some_and(|chain| {
        let head = dotted_head(&chain);
        local_names.contains(head) || module_names.contains(head)
    })
}

/// [`mock_api_call_name`] for an already-rendered dotted chain.
fn resolve_mock_api_chain(chain: &str, imports: &ImportMap) -> Option<String> {
    if imports.aliases.contains_key(dotted_head(chain)) {
        Some(canonicalize_called_name(chain, imports))
    } else {
        qualify_unbound_mock_name(chain)
    }
}

/// Compute the dot-joined attribute chain at a `call_expression`'s
/// `function` child. Supports bare identifiers (`Repository`) and
/// attribute chains of arbitrary depth (`uuid.uuid4`, `a.b.c.save`).
/// Returns `None` for callable forms we don't model (calls on subscripts,
/// lambda invocations, chained `().method()`-style suffixes, etc.).
fn call_head_chain(call: Node<'_>, source: &[u8]) -> Option<String> {
    let func = call.child_by_field_name("function")?;
    attribute_chain_text(func, source)
}

/// Recursively render an expression as `"a.b.c"`. Returns `None` if the
/// expression contains anything other than identifiers and `attribute`
/// nodes — calls, subscripts, parentheses, etc. break the chain.
pub fn attribute_chain_text(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "identifier" => node.utf8_text(source).ok().map(String::from),
        "attribute" => {
            let object = node.child_by_field_name("object")?;
            let attr = node.child_by_field_name("attribute")?;
            let lhs = attribute_chain_text(object, source)?;
            let rhs = attr.utf8_text(source).ok()?;
            Some(format!("{lhs}.{rhs}"))
        }
        _ => None,
    }
}

/// Collect, dedupe, sort, and `self.*`-filter the called-name chains for
/// one test body.
fn called_names_for_test(calls: &[Node<'_>], source: &[u8]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for call in calls {
        if let Some(chain) = call_head_chain(*call, source) {
            if chain == "self" || chain.starts_with("self.") {
                continue;
            }
            set.insert(chain);
        }
    }
    set.into_iter().collect()
}

/// Count `@patch`-shaped decorators on a `decorated_definition` node.
///
/// Recognised decorator shapes:
/// - `@patch` (bare identifier)
/// - `@<something>.patch` (any attribute chain ending in `.patch`, e.g.
///   `mock.patch`, `unittest.mock.patch`)
/// - `@patch.object`, `@patch.dict`, … (any attribute chain whose head
///   identifier is `patch`)
/// - the same forms when used as call expressions: `@patch('a')`,
///   `@mock.patch('a')`, `@patch.object(SomeClass, 'method')`.
fn count_patch_decorators(decorated: Node<'_>, source: &[u8], imports: &ImportMap) -> u64 {
    let mut count: u64 = 0;
    for decorator in decorator_nodes(decorated) {
        if decorator_is_patch(decorator, source)
            || decorator_resolves_to_patch(decorator, source, imports)
        {
            count = count.saturating_add(1);
        }
    }
    count
}

/// True iff a decorator's target resolves through the import map to a
/// patch: `@mock.patch.object(...)` under `from unittest import mock`, which
/// the shape test in [`decorator_is_patch`] misses (neither end of the chain
/// is `patch`).
fn decorator_resolves_to_patch(decorator: Node<'_>, source: &[u8], imports: &ImportMap) -> bool {
    decorator_target(decorator)
        .and_then(|t| attribute_chain_text(t, source))
        .and_then(|chain| resolve_mock_api_chain(&chain, imports))
        .is_some_and(|canonical| is_patch_call(&canonical))
}

/// Walk a `decorator` node and decide whether its decorator-expression is
/// a `@patch`-shaped form. See [`decorator_target`] for the shared
/// unwrap-bare-or-call-target logic.
fn decorator_is_patch(decorator: Node<'_>, source: &[u8]) -> bool {
    let Some(target) = decorator_target(decorator) else {
        return false;
    };
    match target.kind() {
        "identifier" => target.utf8_text(source).is_ok_and(|t| t == "patch"),
        "attribute" => {
            // Match when the dotted chain ends in `patch` (mock.patch,
            // unittest.mock.patch, …) OR starts with `patch`
            // (patch.object, patch.dict, …). Either pattern qualifies as
            // a "patch-shaped" decorator for counting purposes.
            let Some(chain) = attribute_chain_text(target, source) else {
                return false;
            };
            // Match when either end of the dotted chain is `patch`:
            // - first segment `patch` covers `patch.object`, `patch.dict`,
            //   and the bare `patch` after the early `==` check below.
            // - last segment `patch` covers `mock.patch`,
            //   `unittest.mock.patch`, etc.
            let mut segments = chain.split('.');
            let first = segments.next();
            let last = segments.next_back().or(first);
            first == Some("patch") || last == Some("patch")
        }
        _ => false,
    }
}

/// Count `@pytest.fixture` / `@fixture` decorators on every
/// `decorated_definition` in the file. The fixture decoration can apply
/// to module-level functions, methods inside any class (test class or
/// not), or even nested defs — pytest itself only collects module-level
/// and class-scoped ones, but the spec asks for a coarse file-level
/// count, so we count any `decorated_definition` descendant.
fn count_fixture_decorators(root: Node<'_>, source: &[u8]) -> u64 {
    let mut count: u64 = 0;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "decorated_definition" {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "decorator" && decorator_is_fixture(child, source) {
                    count = count.saturating_add(1);
                }
            }
        }
        // Recurse into every named child — we want to find decorated defs
        // nested arbitrarily deep (inside classes, conditionals, etc.).
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            // Skip the decorators themselves to avoid re-entering them.
            if child.kind() != "decorator" {
                stack.push(child);
            }
        }
    }
    count
}

/// True iff a `decorator` node is `@pytest.fixture` (with or without
/// parens) or `@fixture` (with or without parens). Anything else is
/// not a pytest fixture decoration for counting purposes.
fn decorator_is_fixture(decorator: Node<'_>, source: &[u8]) -> bool {
    let Some(target) = decorator_target(decorator) else {
        return false;
    };
    match target.kind() {
        "identifier" => target.utf8_text(source).is_ok_and(|t| t == "fixture"),
        "attribute" => attribute_chain_text(target, source).is_some_and(|c| c == "pytest.fixture"),
        _ => false,
    }
}

/// Unwrap a `decorator` node to the identifier-or-attribute that names
/// the decorator. For `@foo` and `@a.b` returns the `foo` / `a.b` node;
/// for `@foo(...)` and `@a.b(...)` returns the `function` child of the
/// inner `call`. Returns `None` for shapes we don't classify (subscripts,
/// lambdas, etc.).
fn decorator_target(decorator: Node<'_>) -> Option<Node<'_>> {
    let expr = decorator.named_child(0)?;
    if expr.kind() == "call" {
        expr.child_by_field_name("function")
    } else {
        Some(expr)
    }
}

/// Build the per-file [`ImportMap`] by walking the module's top-level
/// `import_statement` and `import_from_statement` nodes. Phase 1 returns
/// the map for downstream consumption by Phase 2 (`sut_calls` resolution);
/// no resolution logic lives in this module.
fn build_import_map(root: Node<'_>, source: &[u8]) -> ImportMap {
    let mut map = ImportMap::default();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        match child.kind() {
            "import_statement" => record_import_statement(child, source, &mut map),
            "import_from_statement" => record_import_from(child, source, &mut map),
            _ => {}
        }
    }
    map
}

/// Record one `import_statement` (e.g. `import foo`, `import foo.bar`,
/// `import foo as f`, `import foo.bar as fb`, `import a, b`).
fn record_import_statement(stmt: Node<'_>, source: &[u8], map: &mut ImportMap) {
    let mut cursor = stmt.walk();
    for child in stmt.named_children(&mut cursor) {
        match child.kind() {
            "dotted_name" => {
                if let Some(full) = attribute_or_dotted_text(child, source) {
                    let local = dotted_head(&full).to_string();
                    map.aliases.insert(local, full);
                }
            }
            "aliased_import" => {
                // (aliased_import name: (dotted_name) alias: (identifier))
                if let (Some(name_node), Some(alias_node)) =
                    (child.child_by_field_name("name"), child.child_by_field_name("alias"))
                {
                    if let (Some(full), Ok(alias)) =
                        (attribute_or_dotted_text(name_node, source), alias_node.utf8_text(source))
                    {
                        map.aliases.insert(alias.to_string(), full);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Record one `import_from_statement` (e.g. `from foo import bar`,
/// `from foo import bar as b`, `from foo import *`, `from foo import a, b`).
///
/// The alias-map value is the **canonical full dotted name** of the local
/// binding — i.e. `source_module + . + imported_name`. This lets Phase 2
/// produce the canonical form `myproj.repository.Repository.save` from the
/// raw call chain `Repository.save`. For aliased imports
/// (`from foo import bar as b`), the alias-map key is the alias and the
/// value is `foo.bar`; the originally imported name (`bar`) is the suffix
/// of the canonical, not the alias.
fn record_import_from(stmt: Node<'_>, source: &[u8], map: &mut ImportMap) {
    // The `module_name` field carries the source module's dotted name.
    let Some(module_node) = stmt.child_by_field_name("module_name") else {
        return;
    };
    let Some(source_module) = attribute_or_dotted_text(module_node, source) else {
        return;
    };

    // Single pass over named children. Two-phase to avoid holding the cursor
    // across mutations on `map`.
    let mut buffered: Vec<(String, String)> = Vec::new();
    let mut cursor = stmt.walk();
    for child in stmt.named_children(&mut cursor) {
        if child.id() == module_node.id() {
            continue;
        }
        match child.kind() {
            "wildcard_import" => {
                map.star_sources.insert(source_module);
                return;
            }
            "dotted_name" => {
                if let Some(imported) = attribute_or_dotted_text(child, source) {
                    let imported_head = dotted_head(&imported).to_string();
                    let canonical = format!("{source_module}.{imported_head}");
                    buffered.push((imported_head, canonical));
                }
            }
            "aliased_import" => {
                // (aliased_import name: (dotted_name) alias: (identifier))
                if let (Some(name_node), Some(alias_node)) =
                    (child.child_by_field_name("name"), child.child_by_field_name("alias"))
                {
                    if let (Some(imported), Ok(alias)) =
                        (attribute_or_dotted_text(name_node, source), alias_node.utf8_text(source))
                    {
                        let canonical = format!("{source_module}.{imported}");
                        buffered.push((alias.to_string(), canonical));
                    }
                }
            }
            _ => {}
        }
    }
    for (local, canonical) in buffered {
        map.aliases.insert(local, canonical);
    }
}

/// Render a `dotted_name` or `attribute` node as its dotted text.
fn attribute_or_dotted_text(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "dotted_name" => {
            // `dotted_name` children alternate `identifier` and `.` tokens
            // — collect just the identifiers.
            let mut parts: Vec<&str> = Vec::new();
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "identifier" {
                    if let Ok(t) = child.utf8_text(source) {
                        parts.push(t);
                    }
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("."))
            }
        }
        "identifier" => node.utf8_text(source).ok().map(String::from),
        "attribute" => attribute_chain_text(node, source),
        _ => None,
    }
}

/// Collect every `call_expression` node anywhere in the subtree rooted at
/// `node`. Uses the same iterative cursor descent as `collect_asserts`.
fn collect_calls<'a>(node: Node<'a>, out: &mut Vec<Node<'a>>) {
    collect_descendants(node, "call", out);
}

/// Collect every `assert_statement` node anywhere in the subtree rooted at
/// `node`.
fn collect_asserts<'a>(node: Node<'a>, out: &mut Vec<Node<'a>>) {
    collect_descendants(node, "assert_statement", out);
}

/// Select the calls in `calls` that make up a whole expression statement
/// and invoke a Mock-API assertion method on some receiver:
/// `m.assert_called_once_with(1)`, `self.client.send.assert_called()`,
/// `mocks["a"].assert_not_called()`.
///
/// These raise `AssertionError` themselves, so each is an assertion site —
/// and always a mock-targeting one. A receiver of bare `self` is rejected:
/// `self.assert_called_with(...)` is a helper on the test class, not a mock
/// (the same lookalike [`collect_unittest_asserts`] rejects by case).
///
/// Calls *inside* an `assert` statement are not matched here — that shape is
/// an `assert_statement`, classified by [`assert_targets_mock_api`].
fn collect_bare_mock_asserts<'a>(calls: &[Node<'a>], source: &[u8], out: &mut Vec<Node<'a>>) {
    out.extend(calls.iter().copied().filter(|call| {
        let is_whole_statement = call
            .parent()
            .is_some_and(|p| p.kind() == "expression_statement" && p.named_child_count() == 1);
        if !is_whole_statement {
            return false;
        }
        let Some(func) = call.child_by_field_name("function").filter(|f| f.kind() == "attribute")
        else {
            return false;
        };
        let method = func.child_by_field_name("attribute").and_then(|a| a.utf8_text(source).ok());
        let receiver_is_self = func
            .child_by_field_name("object")
            .is_some_and(|o| o.kind() == "identifier" && o.utf8_text(source).ok() == Some("self"));
        method.is_some_and(is_mock_assert_method) && !receiver_is_self
    }));
}

/// Collect every `with_statement` in the subtree that opens
/// `pytest.raises(...)` on one of its items. These are treated as effective
/// assertions (a pytest test passes when the expected exception is raised
/// inside the block, so the `with` line is the assertion site). Each
/// statement counts once, however many of its items are raises calls.
fn collect_raises_blocks<'a>(
    node: Node<'a>,
    source: &[u8],
    imports: &ImportMap,
    out: &mut Vec<Node<'a>>,
) {
    collect_with_blocks(node, source, out, |chain| is_pytest_raises(chain, imports));
}

/// True iff a call-head chain names pytest's `raises`: resolved through the
/// import map (`pt.raises` under `import pytest as pt`, `expect_error` under
/// `from pytest import raises as expect_error`), or spelled as a bare
/// `raises` that no import in the file binds.
///
/// An unbound bare `raises` (star import, injected name) is taken to be
/// pytest's; the tiny false-positive risk (an unrelated `raises()` context
/// manager) is accepted for the UX win on the very common pytest pattern.
/// A `raises` the file imports from somewhere else is not pytest's.
fn is_pytest_raises(chain: &str, imports: &ImportMap) -> bool {
    canonicalize_called_name(chain, imports) == "pytest.raises"
        || (chain == "raises" && !imports.aliases.contains_key("raises"))
}

/// Collect every `call_expression` in `calls` whose dotted call-head matches
/// the strict `camelCase` `self.assert<Upper…>` shape used by
/// `unittest.TestCase` assertion methods (`self.assertEqual`,
/// `self.assertTrue`, `self.assertIn`, the bare `self.assert`, …). These
/// count as effective assertions just like a bare `assert`.
///
/// Gated on `in_class` because outside a class context
/// `self.*` cannot bind to a `TestCase` receiver. Inside `Test*` classes
/// pytest happily collects unittest subclasses, so we accept any
/// `camelCase` `self.assert*` head without further static checks.
///
/// The `camelCase` rule deliberately rejects `snake_case` lookalikes like
/// `self.assert_called_with` (which belongs to `Mock`'s API, not unittest)
/// and prefix collisions like `self.assertion_count(...)` or
/// `self.assert_logged(...)` (user-defined helpers that are not effective
/// assertions). Callers pass the body's `calls` vector that was already
/// collected once during `build_record` — this function does not rewalk
/// the tree.
fn collect_unittest_asserts<'a>(
    calls: &[Node<'a>],
    in_class: bool,
    source: &[u8],
    out: &mut Vec<Node<'a>>,
) {
    if !in_class {
        return;
    }
    for &call in calls {
        if let Some(head) = call_head_chain(call, source) {
            if let Some(method) = head.strip_prefix("self.") {
                if is_unittest_assert_method(method) {
                    out.push(call);
                }
            }
        }
    }
}

/// Strict `camelCase` predicate: `assert` followed by either nothing
/// (the bare `assert` method) or an uppercase ASCII letter. Rejects
/// `assert_called_with` (Mock API), `assertion_count` (user helper),
/// `asserter` (anything starting with `assert<lowercase>`).
fn is_unittest_assert_method(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("assert") else {
        return false;
    };
    match rest.as_bytes().first() {
        None => true,
        Some(b) => b.is_ascii_uppercase(),
    }
}

/// Iterative tree-sitter cursor descent: collect every descendant of
/// `node` whose `kind() == target_kind`. Walks the subtree iteratively,
/// avoiding the per-node cursor allocations that a children-iterator loop
/// would incur. Bounded to the subtree rooted at `node` — we must not
/// ascend past the starting node when backing out of dead-ends.
fn collect_descendants<'a>(node: Node<'a>, target_kind: &str, out: &mut Vec<Node<'a>>) {
    let mut cursor = node.walk();
    let start_id = node.id();
    loop {
        let current = cursor.node();
        if current.kind() == target_kind {
            out.push(current);
        }

        if cursor.goto_first_child() {
            continue;
        }
        if current.id() != start_id && cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return;
            }
            if cursor.node().id() == start_id {
                return;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// Decide whether an `assert_statement` targets a Mock-API attribute.
///
/// The asserted expression is the first named child; an optional `msg`
/// after the comma is ignored. The verdict is [`reads_mock_api`] on that
/// expression — see there for the recognised shapes.
fn assert_targets_mock_api(assert_stmt: Node<'_>, source: &[u8]) -> bool {
    first_asserted_expression(assert_stmt).is_some_and(|expr| reads_mock_api(expr, source))
}

/// Return the first asserted expression of an `assert_statement`. The first
/// child is the `assert` keyword; the next named child is the expression.
fn first_asserted_expression(assert_stmt: Node<'_>) -> Option<Node<'_>> {
    assert_stmt.named_child(0)
}

/// The builtin whose result over a Mock-API attribute is still a fact about
/// the mock: `len(m.call_args_list) == 2` counts calls just as
/// `m.call_count == 2` does.
const LEN_BUILTIN: &str = "len";

/// True iff `expr` inspects a Mock-API attribute, so asserting on its truth
/// verifies the test double rather than the system under test.
///
/// Recognised shapes, and only these:
///
/// * an attribute access whose name is in
///   [`crate::mock_api::MOCK_API_ATTRIBUTES`] — `m.called`,
///   `repo.save.call_count` — or anything reached *through* one:
///   `m.call_args.kwargs`, `m.call_args[0][0]`, `m.call_args.kwargs.get("x")`;
/// * a call on such an attribute chain — `m.assert_called_once_with(1)`;
/// * `len(<one of the above>)`;
/// * `not <one of the above>`, and parentheses around any of them;
/// * a comparison with at least one operand of the above shapes —
///   `m.call_count == 2`, `m.call_count == len(items)`. The other side does
///   not rescue it: comparing the mock's call log against anything is still
///   a statement about the mock. `result == m.return_value` does not match,
///   since `return_value` is configuration, not part of the inspected API.
///
/// * `and` / `or` whose operands *all* have one of the above shapes —
///   `m.called and m.call_count == 1`. One real operand makes the whole
///   expression real verification.
///
/// Everything else — bare names, arbitrary calls such as
/// `helper(m.call_count)` — is not mock-targeting. Note the direction this
/// leans: a `true` here removes a site from the verification tally, so
/// widening it under-credits verification, the safe failure mode.
fn reads_mock_api(expr: Node<'_>, source: &[u8]) -> bool {
    match expr.kind() {
        "attribute" => {
            let name = expr.child_by_field_name("attribute").and_then(|a| a.utf8_text(source).ok());
            name.is_some_and(is_mock_api_attribute)
                || expr.child_by_field_name("object").is_some_and(|o| reads_mock_api(o, source))
        }
        "subscript" => expr.child_by_field_name("value").is_some_and(|v| reads_mock_api(v, source)),
        "call" => {
            let Some(func) = expr.child_by_field_name("function") else {
                return false;
            };
            match func.kind() {
                "attribute" => reads_mock_api(func, source),
                "identifier" if func.utf8_text(source).ok() == Some(LEN_BUILTIN) => {
                    sole_positional_argument(expr).is_some_and(|a| reads_mock_api(a, source))
                }
                _ => false,
            }
        }
        "not_operator" => {
            expr.child_by_field_name("argument").is_some_and(|a| reads_mock_api(a, source))
        }
        "parenthesized_expression" => {
            expr.named_child(0).is_some_and(|i| reads_mock_api(i, source))
        }
        // Every operand must read the mock: `m.called and result == 3`
        // carries a real check in its right operand.
        "boolean_operator" => ["left", "right"]
            .iter()
            .all(|f| expr.child_by_field_name(f).is_some_and(|o| reads_mock_api(o, source))),
        "comparison_operator" => any_named_child(expr, |op| reads_mock_api(op, source)),
        _ => false,
    }
}

/// The single positional argument of a call, or `None` when the call has
/// any other argument shape.
fn sole_positional_argument(call: Node<'_>) -> Option<Node<'_>> {
    let args = call.child_by_field_name("arguments")?;
    if args.named_child_count() != 1 {
        return None;
    }
    args.named_child(0).filter(|a| a.kind() != "keyword_argument")
}

/// The `unittest` keyword argument that carries a failure message. Its value
/// is never the thing being verified, so it takes no part in classifying a
/// `self.assertXxx(...)` call.
const UNITTEST_MSG_KEYWORD: &str = "msg";

/// Decide whether a `self.assertXxx(...)` call targets the Mock API.
///
/// True iff at least one argument [`reads_mock_api`] and every other
/// argument is inert — a literal, a Mock-API assertion helper such as
/// `call(...)` / `ANY`, or a container of those (see [`is_inert_operand`]).
/// `self.assertEqual(m.call_count, 1)` and `self.assertFalse(m.called)`
/// match; `self.assertEqual(m.call_count, len(items))` does not.
///
/// Stricter than the comparison rule in [`reads_mock_api`] on purpose: a
/// unittest argument list does not mark which side is the value under test,
/// so a non-mock, non-literal argument might be exactly that.
fn unittest_assert_targets_mock_api(call: Node<'_>, source: &[u8], imports: &ImportMap) -> bool {
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    let verdict = args
        .named_children(&mut cursor)
        .filter_map(|arg| {
            if arg.kind() != "keyword_argument" {
                return Some(arg);
            }
            let name = arg.child_by_field_name("name").and_then(|n| n.utf8_text(source).ok());
            if name == Some(UNITTEST_MSG_KEYWORD) {
                None
            } else {
                arg.child_by_field_name("value")
            }
        })
        // `None` short-circuits on the first argument that is neither a
        // mock read nor inert; otherwise the fold tracks "seen a mock read".
        .try_fold(false, |any_mock, operand| {
            if reads_mock_api(operand, source) {
                Some(true)
            } else if is_inert_operand(operand, source, imports) {
                Some(any_mock)
            } else {
                None
            }
        })
        .unwrap_or(false);
    verdict
}

/// True iff `expr` cannot carry a value the system under test produced: a
/// literal (number, string, `True` / `False` / `None`, `...`, a negated
/// number), a name resolving to a Mock-API assertion helper (`ANY`,
/// `call(...)`, `call.save(...)`, `mock.call(...)`), or a list / tuple /
/// set / dict built only from those.
///
/// The arguments of a `call(...)` helper are not inspected: whatever they
/// hold, the comparison is still against the mock's recorded calls.
fn is_inert_operand(expr: Node<'_>, source: &[u8], imports: &ImportMap) -> bool {
    match expr.kind() {
        "integer" | "float" | "true" | "false" | "none" | "ellipsis" => true,
        // An f-string's `interpolation` children carry live values.
        "string" => !any_named_child(expr, |c| c.kind() == "interpolation"),
        "concatenated_string" => all_named_children(expr, |c| is_inert_operand(c, source, imports)),
        "unary_operator" => expr
            .child_by_field_name("argument")
            .is_some_and(|a| matches!(a.kind(), "integer" | "float")),
        "parenthesized_expression" => {
            expr.named_child(0).is_some_and(|i| is_inert_operand(i, source, imports))
        }
        "list" | "tuple" | "set" => {
            all_named_children(expr, |e| is_inert_operand(e, source, imports))
        }
        "dictionary" => all_named_children(expr, |pair| {
            pair.kind() == "pair"
                && ["key", "value"].iter().all(|field| {
                    pair.child_by_field_name(field)
                        .is_some_and(|n| is_inert_operand(n, source, imports))
                })
        }),
        "identifier" | "attribute" => attribute_chain_text(expr, source)
            .is_some_and(|chain| resolves_to_mock_assertion_helper(&chain, imports)),
        "call" => call_head_chain(expr, source)
            .is_some_and(|chain| resolves_to_mock_assertion_helper(&chain, imports)),
        _ => false,
    }
}

/// True iff a raw dotted name resolves, through the file's import map, to a
/// Mock-API assertion helper (`call`, `ANY`).
fn resolves_to_mock_assertion_helper(chain: &str, imports: &ImportMap) -> bool {
    is_mock_assertion_helper(&canonicalize_called_name(chain, imports))
}

/// True iff `pred` holds for every named child of `node`. Owns the cursor,
/// so callers need not bind the result to outlive the iterator's borrow.
fn all_named_children(node: Node<'_>, pred: impl FnMut(Node<'_>) -> bool) -> bool {
    let mut cursor = node.walk();
    let all = node.named_children(&mut cursor).all(pred);
    all
}

/// True iff `pred` holds for at least one named child of `node`.
fn any_named_child(node: Node<'_>, pred: impl FnMut(Node<'_>) -> bool) -> bool {
    let mut cursor = node.walk();
    let any = node.named_children(&mut cursor).any(pred);
    any
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn parse(src: &str) -> Vec<TestRecord> {
        parse_python_file(src, &PathBuf::from("synthetic.py")).expect("parse").test_functions
    }

    fn parse_full(src: &str) -> ParsedFile {
        parse_python_file(src, &PathBuf::from("synthetic.py")).expect("parse")
    }

    /// `helper_assertion_count` of a one-test file whose body is `body`.
    fn guarded_raise_count(prelude: &str, body: &str) -> u64 {
        let indented = body.replace('\n', "\n    ");
        let recs = parse(&format!("{prelude}\ndef test_it():\n    {indented}\n"));
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].assertion_count, 0, "a raise stays out of assertion_count");
        recs[0].helper_assertion_count
    }

    #[test]
    fn guarded_assertion_error_raises_are_helper_assertions() {
        for body in [
            "if f() != 1:\n    raise AssertionError('no')",
            "if f() != 1:\n    raise AssertionError",
            "if f() == 1:\n    pass\nelse:\n    raise AssertionError('no')",
            "if f() != 1:\n    raise AssertionError('no') from None",
            "for x in f():\n    raise AssertionError(x)",
            "match f():\n    case 2:\n        raise AssertionError('no')",
            "try:\n    f()\n    raise AssertionError('no')\nexcept ValueError as e:\n    pass",
            "try:\n    f()\nexcept (ValueError, KeyError):\n    pass\nelse:\n    raise AssertionError",
            "try:\n    if f() != 1:\n        raise AssertionError\nfinally:\n    g()",
            "with open(p):\n    if f() != 1:\n        raise AssertionError",
            "while f():\n    raise AssertionError('no')",
            "if f() == 1:\n    pass\nelif f() == 2:\n    raise AssertionError('no')",
            "for x in f():\n    break\nelse:\n    raise AssertionError('no')",
            "try:\n    f()\nfinally:\n    if g():\n        raise AssertionError",
            "try:\n    f()\nexcept KeyError:\n    if g():\n        raise AssertionError\nexcept Exception:\n    pass",
            "try:\n    try:\n        f()\n        raise AssertionError\n    except KeyError:\n        pass\nfinally:\n    g()",
        ] {
            assert_eq!(guarded_raise_count("", body), 1, "{body}");
        }
        let builtins = "import builtins as b";
        assert_eq!(guarded_raise_count(builtins, "if f():\n    raise b.AssertionError"), 1);
    }

    #[test]
    fn raises_that_are_unconditional_or_cannot_escape_are_not_credited() {
        for body in [
            "raise AssertionError('always')",
            "with open(p):\n    raise AssertionError('always')",
            "try:\n    raise AssertionError('always')\nfinally:\n    g()",
            "try:\n    f()\nexcept ValueError:\n    raise AssertionError('renamed')",
            "try:\n    if f():\n        raise AssertionError\nexcept AssertionError as e:\n    pass",
            "try:\n    if f():\n        raise AssertionError\nexcept (KeyError, Exception) as e:\n    pass",
            "try:\n    if f():\n        raise AssertionError\nexcept BaseException:\n    pass",
            "try:\n    if f():\n        raise AssertionError\nexcept:\n    pass",
            "try:\n    if f():\n        raise AssertionError\nexcept errors():\n    pass",
            "try:\n    try:\n        if f():\n            raise AssertionError\n    finally:\n        g()\nexcept Exception:\n    pass",
            "with contextlib.suppress(AssertionError):\n    if f():\n        raise AssertionError",
            "if f():\n    raise ValueError('no')",
            "if f():\n    raise MyAssertionError('no')",
            "if f():\n    raise",
            "def inner():\n    if f():\n        raise AssertionError\nf()",
            "AssertionError = KeyError\nif f():\n    raise AssertionError",
            "try:\n    raise AssertionError('always')\nexcept ValueError:\n    pass",
            "try:\n    # why\n    raise AssertionError('always')\nexcept ValueError:\n    pass",
            "try:\n    if f():\n        raise AssertionError\nexcept* AssertionError:\n    pass",
            "try:\n    if f():\n        raise AssertionError\nexcept:  # noqa\n    pass",
            "try:\n    if f():\n        raise AssertionError\nexcept (KeyError,  # a\n        Exception):\n    pass",
            "try:\n    try:\n        if f():\n            raise AssertionError\n    except Exception:\n        pass\nexcept KeyError:\n    pass",
            "try:\n    try:\n        f()\n    except KeyError:\n        if g():\n            raise AssertionError\nexcept Exception:\n    pass",
            "if f():\n    raise (AssertionError('x'))",
        ] {
            assert_eq!(guarded_raise_count("import contextlib", body), 0, "{body}");
        }
        let imported = "from myproj.errors import AssertionError";
        assert_eq!(guarded_raise_count(imported, "if f():\n    raise AssertionError"), 0);
        let redefined = "class AssertionError(Exception):\n    pass\n";
        assert_eq!(guarded_raise_count(redefined, "if f():\n    raise AssertionError"), 0);
    }

    #[test]
    fn guarded_raises_count_in_async_tests_and_method_helpers() {
        let recs = parse(
            "async def test_a():\n    if await f():\n        raise AssertionError\n\n\
             class TestC:\n    def check(self, x):\n        if x != 1:\n            raise AssertionError(x)\n\n    \
             def test_m(self):\n        self.check(f())\n",
        );
        assert_eq!(recs.len(), 2);
        for r in &recs {
            assert_eq!((r.assertion_count, r.helper_assertion_count), (0, 1), "{}", r.nodeid);
        }
    }

    #[test]
    fn a_raise_inside_a_raises_block_adds_no_helper_site() {
        let recs = parse(
            "import pytest\n\ndef test_it():\n    with pytest.raises(AssertionError):\n        if f():\n            raise AssertionError\n",
        );
        assert_eq!((recs[0].assertion_count, recs[0].helper_assertion_count), (1, 0));
    }

    #[test]
    fn a_raise_in_an_except_clause_counts_once_something_guards_it() {
        let body = "try:\n    f()\nexcept ValueError as e:\n    if e.args != (1,):\n        raise AssertionError(e)";
        assert_eq!(guarded_raise_count("", body), 1);
    }

    /// A checked subprocess call is verification evidence: the child's
    /// non-zero exit status raises `CalledProcessError` in the parent.
    #[test]
    fn checked_subprocess_run_is_external_verification() {
        let src = "\
import subprocess

def test_a():
    subprocess.run([\"prog\"], check=True)
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 0, "assertion_count stays syntactic");
        assert_eq!(recs[0].external_verification_count, 1);
    }

    #[test]
    fn unchecked_subprocess_run_is_not_verification() {
        let src = "\
import subprocess

def test_a():
    subprocess.run([\"prog\"])
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 0);
    }

    #[test]
    fn check_false_is_not_verification() {
        let src = "\
import subprocess

def test_a():
    subprocess.run([\"prog\"], check=False)
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 0);
    }

    #[test]
    fn non_literal_check_value_is_not_verification() {
        // `check=strict` may be true at runtime; the source does not say so,
        // and the signal has to be provable from the source.
        let src = "\
import subprocess

def test_a(strict):
    subprocess.run([\"prog\"], check=strict)
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 0);
    }

    #[test]
    fn check_call_and_check_output_need_no_keyword() {
        let src = "\
import subprocess

def test_a():
    subprocess.check_call([\"prog\"])
    subprocess.check_output([\"prog\"])
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 2);
    }

    #[test]
    fn completed_process_check_returncode_is_verification() {
        let src = "\
import subprocess

def test_a():
    completed = subprocess.run([\"prog\"])
    completed.check_returncode()
";
        let recs = parse(src);
        assert_eq!(
            recs[0].external_verification_count, 1,
            "the unchecked run is not evidence; the explicit check is"
        );
    }

    #[test]
    fn aliased_subprocess_names_resolve_through_the_import_map() {
        let src = "\
import subprocess as sp
from subprocess import check_call
from subprocess import run as run_child

def test_module_alias():
    sp.run([\"prog\"], check=True)

def test_function_alias():
    run_child([\"prog\"], check=True)

def test_direct_import():
    check_call([\"prog\"])
";
        let recs = parse(src);
        assert_eq!(recs.len(), 3);
        for r in &recs {
            assert_eq!(r.external_verification_count, 1, "{} did not resolve", r.nodeid);
        }
    }

    #[test]
    fn check_hidden_in_a_kwargs_splat_is_not_matched() {
        // `**kwargs` may or may not carry `check=True`; the source does not
        // say. Pinned as a deliberate under-count, like the star import.
        let src = "\
import subprocess

def test_a(kwargs):
    subprocess.run([\"prog\"], **kwargs)
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 0);
    }

    #[test]
    fn a_real_assertion_wins_the_ratio_but_keeps_the_evidence() {
        let src = "\
import subprocess

def test_a():
    completed = subprocess.run([\"prog\"], check=True)
    assert completed.stdout == \"ok\"
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 1);
        assert_eq!(recs[0].external_verification_count, 1);
        assert!(
            (recs[0].setup_to_assertion_ratio - 2.0).abs() < f64::EPSILON,
            "the assert branch owns the ratio, got {}",
            recs[0].setup_to_assertion_ratio
        );
    }

    #[test]
    fn a_suppress_elsewhere_in_the_block_does_not_disarm_the_evidence() {
        // Only the `with` that opens `suppress` disarms what it wraps; a
        // later cleanup block in the same body must not reach backwards.
        let src = "\
import contextlib
import subprocess

def test_a():
    with open(\"f\") as fh:
        subprocess.check_call([\"prog\"])
        with contextlib.suppress(ValueError):
            pass
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 1);
    }

    #[test]
    fn a_call_inside_suppress_is_disarmed() {
        let src = "\
import contextlib
import subprocess

def test_a():
    with contextlib.suppress(subprocess.CalledProcessError):
        subprocess.check_call([\"prog\"])
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 0);
    }

    #[test]
    fn star_imported_run_is_not_matched() {
        // `from subprocess import *` binds an unknown set of names, so the
        // head does not canonicalize and the evidence is missed. Pinned
        // because under-counting here is a deliberate choice, not an
        // oversight — see the `verification` module docs.
        let src = "\
from subprocess import *

def test_a():
    run([\"prog\"], check=True)
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 0);
    }

    #[test]
    fn patched_subprocess_is_not_verification() {
        let src = "\
import subprocess
from unittest.mock import patch

@patch(\"subprocess.run\")
def test_a(run):
    subprocess.run([\"prog\"], check=True)
";
        let recs = parse(src);
        assert_eq!(
            recs[0].external_verification_count, 0,
            "a double never exits non-zero, so checking it is not evidence"
        );
    }

    #[test]
    fn monkeypatched_attribute_is_not_verification() {
        let src = "\
import subprocess as sp

def test_a(monkeypatch):
    monkeypatch.setattr(sp, \"check_call\", lambda *a: None)
    sp.check_call([\"prog\"])
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 0, "the patch target canonicalizes too");
    }

    #[test]
    fn context_manager_patch_shadows_the_target() {
        let src = "\
import subprocess
from unittest.mock import patch

def test_a():
    with patch(\"subprocess.check_call\"):
        subprocess.check_call([\"prog\"])
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 0);
    }

    #[test]
    fn parameter_shadowing_beats_the_module_import() {
        let src = "\
import subprocess

def test_a(subprocess):
    subprocess.run([\"prog\"], check=True)
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 0);
    }

    #[test]
    fn verification_in_an_uncalled_nested_def_is_not_counted() {
        let src = "\
import subprocess

def test_a():
    def helper():
        subprocess.check_call([\"prog\"])
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 0);
    }

    #[test]
    fn patching_something_else_leaves_the_evidence_alone() {
        let src = "\
import subprocess
from unittest.mock import patch

@patch(\"myproj.thing\")
def test_a(thing):
    subprocess.run([\"prog\"], check=True)
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 1);
    }

    #[test]
    fn unrelated_run_with_check_true_is_not_verification() {
        // A local collaborator that happens to expose `run(check=...)` is
        // not a subprocess: the head does not canonicalize to `subprocess`.
        let src = "\
def test_a(runner):
    runner.run([\"prog\"], check=True)
";
        let recs = parse(src);
        assert_eq!(recs[0].external_verification_count, 0);
    }

    #[test]
    fn verification_is_counted_inside_test_classes() {
        let src = "\
import subprocess

class TestThing:
    def test_a(self):
        subprocess.check_call([\"prog\"])
";
        let recs = parse(src);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].external_verification_count, 1);
    }

    #[test]
    fn verification_site_replaces_the_body_height_in_the_setup_ratio() {
        // Same body twice; only the `check=True` differs. The unchecked one
        // falls back to the body height (4 rows below the `def`), the checked
        // one measures to its verification call site (row 1 below the `def`).
        let src = "\
import subprocess

def test_checked():
    cmd = [\"prog\"]
    subprocess.run(cmd, check=True)
    cleanup = True
    del cleanup

def test_unchecked():
    cmd = [\"prog\"]
    subprocess.run(cmd)
    cleanup = True
    del cleanup
";
        let recs = parse(src);
        let checked = recs.iter().find(|r| r.nodeid.ends_with("test_checked")).expect("checked");
        let unchecked =
            recs.iter().find(|r| r.nodeid.ends_with("test_unchecked")).expect("unchecked");
        assert!(
            (checked.setup_to_assertion_ratio - 2.0).abs() < f64::EPSILON,
            "expected the rows up to the verification call site, got {}",
            checked.setup_to_assertion_ratio
        );
        assert!(
            (unchecked.setup_to_assertion_ratio - 4.0).abs() < f64::EPSILON,
            "expected the body height, got {}",
            unchecked.setup_to_assertion_ratio
        );
    }

    /// `assert m.assert_called_once_with(1)` always fails at runtime — the
    /// method returns `None` — so no passing suite contains it, but a broken
    /// one might, and it is still unambiguously about the mock. Kept as the
    /// one test pinning that shape; fixtures use the bare-call idiom.
    #[test]
    fn only_mock_asserts_predicate_is_true_for_pure_mock_test() {
        let src = "\
def test_a():
    assert mock.assert_called_once_with(1)
    assert repo.save.assert_called()
";
        let recs = parse(src);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].assertion_count, 2);
        assert!(recs[0].only_asserts_on_mock);
    }

    #[test]
    fn mixed_asserts_yield_false() {
        let src = "\
def test_b():
    assert x == 1
    assert mock.assert_called()
";
        let recs = parse(src);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].assertion_count, 2);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn isinstance_assert_is_non_mock() {
        let src = "\
def test_c():
    assert isinstance(x, Foo)
";
        let recs = parse(src);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn zero_asserts_yield_false() {
        let src = "\
def test_d():
    pass
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 0);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn chained_attribute_uses_last_segment() {
        // The final attribute in the chain decides — even though `save` is
        // not a mock-API name, the outermost `.assert_called_once_with` is.
        let src = "\
def test_e():
    assert a.b.c.save.assert_called_once_with(1)
";
        let recs = parse(src);
        assert!(recs[0].only_asserts_on_mock);
    }

    #[test]
    fn bare_attribute_without_call_is_recognised() {
        // `.called` is a property, not a method — no parentheses.
        let src = "\
def test_f():
    assert mock.called
";
        let recs = parse(src);
        assert!(recs[0].only_asserts_on_mock);
    }

    #[test]
    fn non_attribute_call_is_non_mock() {
        let src = "\
def test_g():
    assert add(2, 3) == 5
";
        let recs = parse(src);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn parenthesized_mock_attribute_is_recognised() {
        // Parens do not change semantics; `(mock.called)` is still a
        // mock-API attribute access.
        let src = "\
def test_h():
    assert (mock.called)
    assert (repo.save.assert_called_once_with(1))
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 2);
        assert!(recs[0].only_asserts_on_mock);
    }

    // ---- Mock-assertion idioms (bare calls, comparisons, `not`, unittest) ----

    /// A bare `m.assert_*(...)` statement raises on its own, so it is an
    /// assertion site — and always a mock one.
    #[test]
    fn bare_mock_assert_call_is_a_mock_assertion() {
        let src = "\
def test_a():
    m = Mock()
    m(1)
    m.assert_called_once_with(1)
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 1);
        assert_eq!(recs[0].mock_assertion_count, 1);
        assert!(recs[0].only_asserts_on_mock);
    }

    /// Regression for #35: `AsyncMock` await assertions are mock assertions
    /// exactly like their `assert_called*` counterparts.
    #[test]
    fn bare_async_mock_await_assert_is_a_mock_assertion() {
        let src = "\
def test_awaited():
    m = mock.AsyncMock()
    m.assert_awaited_once()
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 1);
        assert_eq!(recs[0].mock_assertion_count, 1);
        assert!(recs[0].only_asserts_on_mock);
    }

    /// Regression for #35: reading `await_count` / `mock_calls` in an
    /// `assert` targets the mock.
    #[test]
    fn await_and_mock_calls_attributes_are_mock_assertions() {
        let src = "\
def test_a():
    m = AsyncMock()
    assert m.await_count == 1
    assert m.mock_calls == [call(1)]
    assert m.method_calls == []
    assert m.await_args_list == []
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 4);
        assert_eq!(recs[0].mock_assertion_count, 4);
        assert!(recs[0].only_asserts_on_mock);
    }

    #[test]
    fn every_assert_method_in_the_mock_api_counts_as_a_bare_assertion() {
        let src = "\
def test_a():
    m.assert_called()
    m.assert_called_with(1)
    m.assert_called_once()
    m.assert_called_once_with(1)
    m.assert_not_called()
    m.assert_any_call(1)
    m.assert_has_calls([])
    self.client.send.assert_called_once()
    mocks['a'].assert_called()
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 9);
        assert_eq!(recs[0].mock_assertion_count, 9);
        assert!(recs[0].only_asserts_on_mock);
    }

    #[test]
    fn bare_non_assert_calls_are_not_assertions() {
        // `called` / `call_count` are attributes, not assertion methods, and
        // `save` is not mock API at all. A bare `self.assert_called_with`
        // has `self` itself as receiver: a user helper on the test class,
        // not a mock (the unittest fixture pins this lookalike).
        let src = "\
class TestX:
    def test_a(self):
        m.save(1)
        m.called
        m.reset_mock()
        self.assert_called_with('x')
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 0);
        assert_eq!(recs[0].mock_assertion_count, 0);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn bare_mock_assert_beside_a_real_assert_is_mixed() {
        let src = "\
def test_a():
    result = run(m)
    m.assert_called_once_with(1)
    assert result == 3
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 2);
        assert_eq!(recs[0].mock_assertion_count, 1);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn bare_mock_asserts_nested_in_blocks_are_collected() {
        let src = "\
def test_a():
    with patch('a.b') as m:
        run()
        m.assert_called_once()
    for x in xs:
        x.assert_not_called()
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 2);
        assert_eq!(recs[0].mock_assertion_count, 2);
        assert!(recs[0].only_asserts_on_mock);
    }

    #[test]
    fn bare_mock_asserts_are_assertion_sites_for_the_setup_ratio() {
        // def row 0, first bare assertion row 2, two sites → 2 / 2 = 1.0.
        // The zero-assert fallback would have given the body height, 3.0.
        let src = "\
def test_a():
    m = Mock()
    m.assert_not_called()
    m.assert_not_called()
";
        let t = &parse(src)[0];
        assert!(
            (t.setup_to_assertion_ratio - 1.0).abs() < 1e-9,
            "expected 1.0, got {}",
            t.setup_to_assertion_ratio
        );
    }

    #[test]
    fn comparison_on_a_mock_attribute_is_mock_targeting() {
        for expr in [
            "m.call_count == 2",
            "2 == m.call_count",
            "m.call_args == call(1)",
            "m.call_args_list == [call(1), call(2)]",
            "m.called is True",
            "m.call_count == len(items)",
            "len(m.call_args_list) == 2",
            "m.call_args[0][0] == 1",
            "m.call_args.kwargs['x'] == 1",
            "(m.call_count) == 2",
            "m.called and m.call_count == 1",
            "not m.called or m.call_count < 3",
        ] {
            let src = format!("def test_a():\n    assert {expr}\n");
            let recs = parse(&src);
            assert_eq!(recs[0].mock_assertion_count, 1, "`assert {expr}` must target the mock");
            assert!(recs[0].only_asserts_on_mock, "`assert {expr}` must target the mock");
        }
    }

    #[test]
    fn comparison_without_a_mock_attribute_is_real_verification() {
        for expr in [
            "result == m.return_value",
            "result == 3",
            "len(items) == 2",
            "m.call_count == 2 and result == 3",
            "helper(m.call_count) == 2",
        ] {
            let src = format!("def test_a():\n    assert {expr}\n");
            let recs = parse(&src);
            assert_eq!(recs[0].mock_assertion_count, 0, "`assert {expr}` must not target the mock");
            assert!(!recs[0].only_asserts_on_mock, "`assert {expr}` must not target the mock");
        }
    }

    #[test]
    fn negated_mock_attribute_is_mock_targeting() {
        let src = "\
def test_i():
    assert not mock.called
    assert not (repo.save.call_count > 1)
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 2);
        assert_eq!(recs[0].mock_assertion_count, 2);
        assert!(recs[0].only_asserts_on_mock);
    }

    #[test]
    fn negated_real_value_is_not_mock_targeting() {
        let src = "\
def test_i():
    assert not result.failed
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 1);
        assert_eq!(recs[0].mock_assertion_count, 0);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn unittest_asserts_on_mock_attributes_are_mock_targeting() {
        let src = "\
from unittest import mock
from unittest.mock import call, ANY

class TestX(unittest.TestCase):
    def test_a(self):
        self.assertEqual(m.call_count, 1)
        self.assertEqual(1, m.call_count, msg=note)
        self.assertFalse(m.called)
        self.assertTrue(m.call_count == 2)
        self.assertEqual(m.call_args, call(1, ANY))
        self.assertEqual(m.call_args_list, [mock.call(1), call.save(2)])
        self.assertIsNone(m.call_args)
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 7);
        assert_eq!(recs[0].mock_assertion_count, 7);
        assert!(recs[0].only_asserts_on_mock);
    }

    #[test]
    fn unittest_assert_with_a_non_mock_non_literal_argument_is_real() {
        // Unlike `assert m.call_count == len(items)`, the unittest rule asks
        // every non-literal argument to be mock API: the argument list does
        // not say which side is "the value under test".
        for args in ["m.call_count, len(items)", "result, 2", "m.call_args, expected", "1, 1"] {
            let src = format!(
                "class TestX(unittest.TestCase):\n    def test_a(self):\n        self.assertEqual({args})\n"
            );
            let recs = parse(&src);
            assert_eq!(recs[0].assertion_count, 1);
            assert_eq!(
                recs[0].mock_assertion_count, 0,
                "assertEqual({args}) must not target the mock"
            );
            assert!(!recs[0].only_asserts_on_mock, "assertEqual({args}) must not target the mock");
        }
    }

    #[test]
    fn interpolated_string_argument_is_not_inert() {
        // `f"{result}"` carries a value the code produced; only a plain
        // string literal is inert.
        let src = "\
class TestX(unittest.TestCase):
    def test_a(self):
        self.assertEqual(m.call_args[0][0], f\"{result}\")
        self.assertEqual(m.call_args[0][0], f\"fixed\")
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 2);
        assert_eq!(recs[0].mock_assertion_count, 1);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn unresolved_call_helper_is_not_inert() {
        // `call` that does not resolve to `unittest.mock.call` / `mock.call`
        // is an arbitrary function; its result is an expected value.
        let src = "\
from myproj import call

class TestX(unittest.TestCase):
    def test_a(self):
        self.assertEqual(m.call_args, call(1))
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 1);
        assert_eq!(recs[0].mock_assertion_count, 0);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn raises_block_still_disqualifies_bare_mock_assertions() {
        let src = "\
def test_a():
    with pytest.raises(ValueError):
        run(m)
    m.assert_called_once()
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 2);
        assert_eq!(recs[0].mock_assertion_count, 1);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn nested_asserts_in_if_block_are_collected() {
        // Exercises the iterative cursor-descent: asserts nested inside
        // control flow must still be discovered.
        let src = "\
def test_j():
    if True:
        assert mock.assert_called()
        if x:
            assert repo.save.assert_called()
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 2);
        assert!(recs[0].only_asserts_on_mock);
    }

    #[test]
    fn decorated_top_level_test_is_detected() {
        let src = "\
@pytest.mark.parametrize('x', [1, 2])
def test_decorated(x):
    assert x > 0
";
        let recs = parse(src);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].nodeid, "synthetic.py::test_decorated");
        assert_eq!(recs[0].assertion_count, 1);
    }

    #[test]
    fn multi_decorator_test_is_detected() {
        let src = "\
@pytest.mark.slow
@pytest.mark.parametrize('x', [1])
def test_stacked(x):
    assert x
";
        let recs = parse(src);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].nodeid, "synthetic.py::test_stacked");
    }

    #[test]
    fn async_def_test_is_detected() {
        let src = "\
async def test_async_thing():
    assert True
";
        let recs = parse(src);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].nodeid, "synthetic.py::test_async_thing");
        assert_eq!(recs[0].assertion_count, 1);
    }

    #[test]
    fn decorated_async_def_test_is_detected() {
        let src = "\
@pytest.mark.anyio
async def test_decorated_async():
    assert mock.called
";
        let recs = parse(src);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].nodeid, "synthetic.py::test_decorated_async");
        assert!(recs[0].only_asserts_on_mock);
    }

    #[test]
    fn class_nested_test_method_uses_pytest_nodeid_format() {
        let src = "\
class TestFoo:
    def test_bar(self):
        assert 1 == 1
";
        let recs = parse(src);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].nodeid, "synthetic.py::TestFoo::test_bar");
        assert_eq!(recs[0].assertion_count, 1);
    }

    #[test]
    fn decorated_class_method_is_detected() {
        let src = "\
class TestFoo:
    @pytest.mark.skip
    def test_bar(self):
        assert mock.called
";
        let recs = parse(src);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].nodeid, "synthetic.py::TestFoo::test_bar");
        assert!(recs[0].only_asserts_on_mock);
    }

    #[test]
    fn multiple_methods_in_test_class_all_collected() {
        let src = "\
class TestThing:
    def test_one(self):
        assert 1
    @pytest.mark.parametrize('x', [1])
    def test_two(self, x):
        assert x
    async def test_three(self):
        assert True
";
        let recs = parse(src);
        assert_eq!(recs.len(), 3);
        let ids: Vec<&str> = recs.iter().map(|r| r.nodeid.as_str()).collect();
        assert!(ids.contains(&"synthetic.py::TestThing::test_one"));
        assert!(ids.contains(&"synthetic.py::TestThing::test_two"));
        assert!(ids.contains(&"synthetic.py::TestThing::test_three"));
    }

    #[test]
    fn non_test_class_is_ignored() {
        let src = "\
class Helper:
    def test_bar(self):
        assert True
";
        let recs = parse(src);
        assert!(recs.is_empty());
    }

    #[test]
    fn decorated_test_class_methods_are_detected() {
        let src = "\
@some_decorator
class TestFoo:
    def test_bar(self):
        assert 1
";
        let recs = parse(src);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].nodeid, "synthetic.py::TestFoo::test_bar");
    }

    #[test]
    fn non_test_function_named_test_is_skipped() {
        let src = "\
@pytest.fixture
def some_fixture():
    return 1

def helper():
    assert False
";
        let recs = parse(src);
        assert!(recs.is_empty());
    }

    // ---- Run 3 Phase 1 additions ------------------------------------------

    #[test]
    fn mock_construction_counted_for_each_constructor_name() {
        let src = "\
def test_x():
    a = Mock()
    b = MagicMock()
    c = AsyncMock()
    d = create_autospec(Service)
    with patch('mod.thing') as p:
        assert a.called
";
        let parsed = parse_full(src);
        // Five constructor calls in the test body: Mock, MagicMock,
        // AsyncMock, create_autospec, patch.
        assert_eq!(parsed.mock_construction_count, 5);
        assert_eq!(parsed.test_functions.len(), 1);
    }

    #[test]
    fn patch_decorators_counted_on_top_level_and_class_methods() {
        let src = "\
@patch('a')
def test_one():
    assert True

@mock.patch('b')
def test_two():
    assert True

@patch.object(Foo, 'bar')
def test_three():
    assert True

@foo.patch
def test_four():
    assert True

class TestK:
    @patch('z')
    def test_method(self):
        assert True
";
        let parsed = parse_full(src);
        let by_name: std::collections::BTreeMap<&str, u64> = parsed
            .test_functions
            .iter()
            .map(|t| (t.nodeid.rsplit("::").next().unwrap_or(""), t.patch_decorator_count))
            .collect();
        assert_eq!(by_name.get("test_one"), Some(&1));
        assert_eq!(by_name.get("test_two"), Some(&1));
        assert_eq!(by_name.get("test_three"), Some(&1));
        assert_eq!(by_name.get("test_four"), Some(&1));
        assert_eq!(by_name.get("test_method"), Some(&1));
        // Five tests, one patch decorator each → file-level sum = 5.
        assert_eq!(parsed.patch_decorator_count, 5);
    }

    #[test]
    fn patch_decorator_count_handles_stacked_decorators() {
        let src = "\
@patch('a')
@patch('b')
def test_x():
    assert True
";
        let parsed = parse_full(src);
        assert_eq!(parsed.test_functions.len(), 1);
        assert_eq!(parsed.test_functions[0].patch_decorator_count, 2);
        assert_eq!(parsed.patch_decorator_count, 2);
    }

    #[test]
    fn fixture_count_at_file_level_counts_only_pytest_fixtures() {
        let src = "\
import pytest
from dataclasses import dataclass

@pytest.fixture
def fix_a():
    return 1

@fixture
def fix_b():
    return 2

@pytest.fixture()
def fix_c():
    return 3

@dataclass
class Foo:
    x: int

class Bar:
    @property
    def value(self):
        return 1

def test_x():
    assert True
";
        let parsed = parse_full(src);
        assert_eq!(parsed.fixture_count, 3);
    }

    #[test]
    fn setup_to_assertion_ratio_lines_between_def_and_first_assert() {
        let src = "\
def test_x():
    a = 1
    b = 2
    c = 3
    assert a == 1
";
        let parsed = parse_full(src);
        let t = &parsed.test_functions[0];
        // def at row 0, first assert at row 4 → delta 4; one assert → 4/1.
        assert!((t.setup_to_assertion_ratio - 4.0).abs() < 1e-9);
    }

    #[test]
    fn setup_to_assertion_ratio_zero_assert_fallback() {
        let src = "\
def test_x():
    a = 1
    b = 2
    c = 3
";
        let parsed = parse_full(src);
        let t = &parsed.test_functions[0];
        // def at row 0; body's last statement at row 3; ratio = 3 / 1.
        assert!((t.setup_to_assertion_ratio - 3.0).abs() < 1e-9);
    }

    #[test]
    fn setup_to_assertion_ratio_multiple_asserts_divides_by_assertion_count() {
        let src = "\
def test_x():
    a = 1
    assert a == 1
    assert a > 0
";
        let parsed = parse_full(src);
        let t = &parsed.test_functions[0];
        // def at row 0, first assert at row 2 → delta 2; two asserts → 2/2.
        assert!((t.setup_to_assertion_ratio - 1.0).abs() < 1e-9);
    }

    #[test]
    fn called_names_emit_dot_joined_head_chains() {
        let src = "\
def test_x():
    repo.save(1)
    Repository()
    uuid.uuid4()
    assert True
";
        let parsed = parse_full(src);
        let names = &parsed.test_functions[0].called_names;
        assert_eq!(
            names,
            &vec!["Repository".to_string(), "repo.save".to_string(), "uuid.uuid4".to_string()]
        );
    }

    #[test]
    fn called_names_filter_self_calls() {
        let src = "\
class TestT:
    def test_x(self):
        self.assertTrue(True)
        self.client.get('/')
        assert True
";
        let parsed = parse_full(src);
        assert_eq!(parsed.test_functions.len(), 1);
        let names = &parsed.test_functions[0].called_names;
        assert!(names.is_empty(), "expected no called_names, got {names:?}");
    }

    #[test]
    fn called_names_dedup_and_sort_within_test() {
        let src = "\
def test_x():
    repo.save(1)
    repo.save(2)
    repo.load(3)
    assert True
";
        let parsed = parse_full(src);
        let names = &parsed.test_functions[0].called_names;
        assert_eq!(names, &vec!["repo.load".to_string(), "repo.save".to_string()]);
    }

    #[test]
    fn called_names_both_nodeid_shapes() {
        let src = "\
class TestT:
    def test_method(self):
        repo.save(1)
        assert True

def test_top_level():
    Service().run()
    assert True
";
        let parsed = parse_full(src);
        let by_id: std::collections::BTreeMap<&str, &Vec<String>> =
            parsed.test_functions.iter().map(|t| (t.nodeid.as_str(), &t.called_names)).collect();
        let cls =
            by_id.get("synthetic.py::TestT::test_method").expect("class-nested record present");
        assert_eq!(*cls, &vec!["repo.save".to_string()]);
        let top = by_id.get("synthetic.py::test_top_level").expect("top-level record present");
        // `Service().run()` chains a call onto another call — only `Service`
        // is a pure attribute chain at the function child of the outermost
        // call expression; the `.run()` callable's function child is itself
        // a `call`, which `call_head_chain` returns `None` for.
        assert_eq!(*top, &vec!["Service".to_string()]);
    }

    // ---- ImportMap construction (optional Phase 1 work) -------------------

    #[test]
    fn import_map_handles_plain_imports() {
        let src = "\
import foo
import bar.baz
";
        let parsed = parse_full(src);
        assert_eq!(parsed.import_map.aliases.get("foo"), Some(&"foo".to_string()));
        assert_eq!(parsed.import_map.aliases.get("bar"), Some(&"bar.baz".to_string()));
    }

    #[test]
    fn import_map_handles_aliases() {
        let src = "\
import foo.bar as fb
import quux as q
";
        let parsed = parse_full(src);
        assert_eq!(parsed.import_map.aliases.get("fb"), Some(&"foo.bar".to_string()));
        assert_eq!(parsed.import_map.aliases.get("q"), Some(&"quux".to_string()));
    }

    #[test]
    fn import_map_handles_from_imports() {
        // The alias-map value is the canonical full dotted name of the
        // local binding: `source_module + . + imported_name`. For an
        // aliased from-import, the alias is the KEY and the imported name
        // (`baz`) is the suffix of the canonical value.
        let src = "\
from foo import bar
from foo import baz as b
";
        let parsed = parse_full(src);
        assert_eq!(parsed.import_map.aliases.get("bar"), Some(&"foo.bar".to_string()));
        assert_eq!(parsed.import_map.aliases.get("b"), Some(&"foo.baz".to_string()));
    }

    #[test]
    fn import_map_records_star_imports() {
        let src = "\
from foo import *
";
        let parsed = parse_full(src);
        assert!(parsed.import_map.star_sources.contains("foo"));
        // No alias-map entry for star imports.
        assert!(parsed.import_map.aliases.is_empty());
    }

    #[test]
    fn with_pytest_raises_counts_as_assertion() {
        let src = "\
def test_raises_value():
    with pytest.raises(ValueError):
        do_thing()
";
        let recs = parse(src);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].assertion_count, 1);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn bare_raises_counts_as_assertion() {
        let src = "\
def test_raises_bare():
    with raises(KeyError) as ei:
        do_thing()
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 1);
    }

    /// Issue #53: `pytest.raises` counts on any `with` item, not just the
    /// first.
    #[test]
    fn raises_in_a_later_with_item_counts_as_assertion() {
        let src = "\
from contextlib import nullcontext
import pytest

def test_second():
    with nullcontext(), pytest.raises(ValueError):
        int('invalid')

def test_second_bound():
    with nullcontext() as n, pytest.raises(ValueError) as exc_info:
        int('invalid')
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 1);
        assert!(!recs[0].only_asserts_on_mock);
        assert_eq!(recs[1].assertion_count, 1);
    }

    /// Parenthesized `with` items, grouped or single, are unwrapped.
    #[test]
    fn parenthesized_raises_items_count_as_assertion() {
        let src = "\
from contextlib import nullcontext
import pytest

def test_group():
    with (nullcontext() as n, pytest.raises(ValueError) as e):
        int('invalid')

def test_single_parenthesized():
    with (pytest.raises(ValueError)):
        int('invalid')
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 1);
        assert_eq!(recs[1].assertion_count, 1);
    }

    /// A `with` opening both `pytest.raises` and `pytest.warns` is one
    /// assertion site in either item order, not a raises block plus a
    /// helper assertion.
    #[test]
    fn with_raises_and_warns_counts_once() {
        let src = "\
import pytest

def test_raises_first():
    with pytest.raises(ValueError), pytest.warns(UserWarning):
        do_thing()

def test_warns_first():
    with pytest.warns(UserWarning), pytest.raises(ValueError):
        do_thing()
";
        for rec in parse(src) {
            assert_eq!(rec.assertion_count, 1, "{}", rec.nodeid);
            assert_eq!(rec.helper_assertion_count, 0, "{}", rec.nodeid);
        }
    }

    /// A same-file helper whose only check is an aliased raises block in a
    /// later `with` item is a verifying helper.
    #[test]
    fn helper_with_aliased_raises_in_later_item_verifies() {
        let src = "\
from contextlib import nullcontext
import pytest as pt

def check_rejects(value):
    with nullcontext(), pt.raises(ValueError):
        int(value)

def test_uses_helper():
    check_rejects('invalid')
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 0);
        assert_eq!(recs[0].helper_assertion_count, 1);
    }

    /// Issue #53: one `with` statement is one assertion site, however many
    /// of its items are raises calls.
    #[test]
    fn with_statement_with_two_raises_items_counts_once() {
        let src = "\
import pytest

def test_two_items():
    with pytest.raises(ValueError), pytest.raises(KeyError):
        do_thing()
";
        assert_eq!(parse(src)[0].assertion_count, 1);
    }

    /// Issue #53: the raises callee is resolved through the import map.
    #[test]
    fn aliased_pytest_raises_counts_as_assertion() {
        let src = "\
import pytest as pt
from pytest import raises as expect_error

def test_aliased_module():
    with pt.raises(ValueError):
        int('invalid')

def test_aliased_import():
    with expect_error(ValueError) as exc_info:
        int('invalid')
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 1);
        assert_eq!(recs[1].assertion_count, 1);
    }

    /// A name that merely looks like an alias but resolves elsewhere is not
    /// pytest's `raises`.
    #[test]
    fn unrelated_aliased_context_manager_is_not_a_raises_block() {
        let src = "\
from contextlib import suppress as expect_error
import mylib as pt

def test_suppress():
    with expect_error(ValueError):
        do_thing()

def test_other_module():
    with pt.raises(ValueError):
        do_thing()
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 0);
        assert_eq!(recs[1].assertion_count, 0);
    }

    /// The spelling `pytest.raises` / `raises` is not enough when the file's
    /// imports bind that name to something other than pytest.
    #[test]
    fn raises_spelling_bound_to_another_module_is_not_a_raises_block() {
        let src = "\
import mylib as pytest

def test_shadowed_module():
    with pytest.raises(ValueError):
        do_thing()
";
        assert_eq!(parse(src)[0].assertion_count, 0);
        let src = "\
from mylib import raises

def test_foreign_raises():
    with raises(ValueError):
        do_thing()
";
        assert_eq!(parse(src)[0].assertion_count, 0);
    }

    #[test]
    fn raises_block_disqualifies_only_asserts_on_mock() {
        // Mock assert plus a pytest.raises block: the raises block is a
        // non-mock effective assertion, so only_asserts_on_mock must be false.
        let src = "\
def test_mixed():
    assert mock.called
    with pytest.raises(ValueError):
        boom()
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 2);
        assert!(!recs[0].only_asserts_on_mock);
    }

    #[test]
    fn multiple_raises_blocks_each_count() {
        let src = "\
def test_two_raises():
    with pytest.raises(ValueError):
        a()
    with pytest.raises(KeyError):
        b()
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 2);
    }

    #[test]
    fn unrelated_with_block_is_not_an_assertion() {
        // `with open(...)` is not an assertion; only pytest.raises / raises.
        let src = "\
def test_opens_file():
    with open('x') as f:
        f.read()
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 0);
    }

    #[test]
    fn nested_with_pytest_raises_is_collected() {
        // Mirrors `nested_asserts_in_if_block_are_collected`: a raises block
        // buried in control flow must still be discovered.
        let src = "\
def test_nested():
    if cond:
        with pytest.raises(ValueError):
            boom()
";
        let recs = parse(src);
        assert_eq!(recs[0].assertion_count, 1);
    }

    // ---- Phase 2 stubs_count -----------------------------------------------

    #[test]
    fn monkeypatch_calls_increment_stubs_count() {
        let src = "\
def test_x(monkeypatch):
    monkeypatch.setattr(os, 'getcwd', lambda: '/x')
    monkeypatch.setenv('FOO', 'bar')
    monkeypatch.delenv('BAZ', raising=False)
    assert True
";
        let parsed = parse_full(src);
        let t = &parsed.test_functions[0];
        assert_eq!(t.stubs_count, 3);
        assert_eq!(parsed.stubs_count, 3);
    }

    #[test]
    fn mocker_calls_increment_stubs_count() {
        let src = "\
def test_x(mocker):
    mocker.patch('mod.thing')
    mocker.patch.object(Foo, 'bar')
    mocker.spy(Foo, 'baz')
    mocker.MagicMock()
    assert True
";
        let parsed = parse_full(src);
        let t = &parsed.test_functions[0];
        assert_eq!(t.stubs_count, 4);
        assert_eq!(parsed.stubs_count, 4);
    }

    #[test]
    fn stubs_count_is_per_test_and_aggregated_to_file() {
        let src = "\
def test_one(monkeypatch):
    monkeypatch.setattr(os, 'getcwd', lambda: '/x')
    assert True

def test_two(mocker):
    mocker.patch('a')
    mocker.patch('b')
    assert True
";
        let parsed = parse_full(src);
        let by_name: std::collections::BTreeMap<&str, u64> = parsed
            .test_functions
            .iter()
            .map(|t| (t.nodeid.rsplit("::").next().unwrap_or(""), t.stubs_count))
            .collect();
        assert_eq!(by_name.get("test_one"), Some(&1));
        assert_eq!(by_name.get("test_two"), Some(&2));
        assert_eq!(parsed.stubs_count, 3);
    }

    #[test]
    fn unrelated_calls_do_not_increment_stubs_count() {
        // `mock.patch` (Mock-API module) and `monkeypatch.foobar` (unknown
        // method) must not count — STUB_HEADS is a closed list of exact
        // dotted call-heads.
        let src = "\
def test_x(mocker):
    mock.patch('a')
    monkeypatch.foobar()
    repo.save(1)
    assert True
";
        let parsed = parse_full(src);
        assert_eq!(parsed.test_functions[0].stubs_count, 0);
        assert_eq!(parsed.stubs_count, 0);
    }

    #[test]
    fn stubs_count_disjoint_from_mock_construction_count() {
        // A test body that mixes `Mock()` (constructor) with
        // `monkeypatch.setattr` (stub head) reports each on its own axis —
        // the two counts must not collide.
        let src = "\
def test_x(monkeypatch):
    m = Mock()
    monkeypatch.setattr(os, 'getcwd', lambda: '/x')
    assert True
";
        let parsed = parse_full(src);
        assert_eq!(parsed.mock_construction_count, 1);
        assert_eq!(parsed.stubs_count, 1);
        assert_eq!(parsed.test_functions[0].stubs_count, 1);
    }

    // ---- Mock counting independent of spelling (constructors, patches) ----

    #[test]
    fn mock_constructors_resolve_through_the_import_map() {
        let src = "\
import unittest.mock
from unittest import mock
from unittest.mock import MagicMock as MM

def test_x():
    a = mock.Mock()
    b = mock.MagicMock()
    c = unittest.mock.AsyncMock()
    d = MM()
    e = mock.create_autospec(Service)
    assert a is not b
";
        let parsed = parse_full(src);
        assert_eq!(parsed.mock_construction_count, 5);
        assert_eq!(parsed.test_functions[0].mock_construction_count, 5);
    }

    #[test]
    fn backport_mock_module_constructors_count() {
        let src = "\
import mock

def test_x():
    a = mock.Mock()
    b = mock.MagicMock()
    assert a is not b
";
        assert_eq!(parse_full(src).mock_construction_count, 2);
    }

    #[test]
    fn unrelated_constructor_lookalikes_do_not_count() {
        // `factory.Mock()` has an unrelated receiver; `Mock` imported from
        // a project module is not the Mock API; `mock` that no import binds
        // is a local name (`mock = Mock()` is common), not the module.
        let src = "\
from myproj.fakes import Mock as ProjectMock
from myproj import Mock

def test_x(mock):
    a = factory.Mock()
    b = Mock()
    c = mock.Mock()
    d = ProjectMock()
    assert a
";
        let parsed = parse_full(src);
        assert_eq!(parsed.mock_construction_count, 0);
        assert_eq!(parsed.test_functions[0].mock_construction_count, 0);
    }

    #[test]
    fn unimported_bare_constructors_still_count() {
        // A star import or a conftest-provided name leaves `Mock` unbound in
        // the import map; the bare Mock-API spelling still counts.
        let src = "\
from unittest.mock import *

def test_x():
    a = Mock()
    with patch.object(Foo, 'bar'):
        assert a
";
        assert_eq!(parse_full(src).mock_construction_count, 2);
    }

    #[test]
    fn mock_construction_count_is_stored_per_test() {
        let src = "\
def test_a():
    a = Mock()
    assert a

def test_b():
    a = Mock()
    b = MagicMock()
    assert a
";
        let parsed = parse_full(src);
        assert_eq!(parsed.test_functions[0].mock_construction_count, 1);
        assert_eq!(parsed.test_functions[1].mock_construction_count, 2);
        assert_eq!(parsed.mock_construction_count, 3);
    }

    #[test]
    fn patch_calls_count_whatever_the_spelling() {
        let src = "\
from unittest import mock
from unittest.mock import patch

@patch('a.one')
def test_x(one, mocker):
    with patch('a.two'):
        pass
    with mock.patch('a.three'), patch.object(Foo, 'bar'):
        pass
    with mock.patch.dict('os.environ', {}):
        pass
    mocker.patch('a.four')
    mocker.patch.object(Foo, 'baz')
    assert one
";
        let t = &parse(src)[0];
        assert_eq!(t.patch_decorator_count, 1);
        // Four `with` patches plus two `mocker.patch*` calls.
        assert_eq!(t.patch_call_count, 6);
        // Each patch lands in exactly one term of the `mock_overuse` sum:
        // decorator → patch_decorator_count, unittest patch call →
        // mock_construction_count, mocker.patch* → stubs_count.
        assert_eq!(t.mock_construction_count, 4);
        assert_eq!(t.stubs_count, 2);
    }

    #[test]
    fn unrelated_patch_calls_do_not_count() {
        // `requests.patch(url)` is an HTTP verb; `patch.stopall()` installs
        // nothing; `helpers.patch_config()` is not `patch`.
        let src = "\
import requests

def test_x():
    requests.patch('http://x')
    patch.stopall()
    helpers.patch_config()
    assert True
";
        let t = &parse(src)[0];
        assert_eq!(t.patch_call_count, 0);
        assert_eq!(t.mock_construction_count, 0);
    }

    #[test]
    fn resolved_patch_object_decorator_counts() {
        let src = "\
from unittest import mock

@mock.patch.object(Foo, 'bar')
@mock.patch.dict('os.environ', {})
def test_x(bar):
    assert bar
";
        assert_eq!(parse(src)[0].patch_decorator_count, 2);
    }

    #[test]
    fn mocker_constructor_heads_are_stubs() {
        let src = "\
def test_x(mocker):
    a = mocker.Mock()
    b = mocker.MagicMock()
    c = mocker.AsyncMock()
    d = mocker.create_autospec(Service)
    assert a
";
        let t = &parse(src)[0];
        assert_eq!(t.stubs_count, 4);
        assert_eq!(t.mock_construction_count, 0, "stubs and constructions stay disjoint");
        assert_eq!(t.patch_call_count, 0);
    }

    // ---- Helper-based verification ----

    #[test]
    fn library_assertion_helpers_resolve_through_the_import_map() {
        let src = "\
import numpy as np
import pandas.testing as pdt
from polars.testing import assert_frame_equal

def test_a():
    result = compute()
    np.testing.assert_allclose(result, 1.0)
    pdt.assert_series_equal(result, result)
    assert_frame_equal(result, result)
";
        let t = &parse(src)[0];
        assert_eq!(t.assertion_count, 0, "helpers stay out of the syntactic count");
        assert_eq!(t.helper_assertion_count, 3);
        assert!(!t.verifies_nothing());
        assert!(!t.only_asserts_on_mock);
        // def row 5, first helper row 7, three sites → 2 / 3.
        assert!(
            (t.setup_to_assertion_ratio - 2.0 / 3.0).abs() < 1e-9,
            "ratio {}",
            t.setup_to_assertion_ratio
        );
    }

    #[test]
    fn pytest_fail_and_warning_blocks_are_helper_assertions() {
        let src = "\
import pytest
from pytest import deprecated_call

def test_a():
    with pytest.warns(UserWarning):
        warn()
    with deprecated_call():
        old()
    with pytest.warns(DeprecationWarning) as record:
        old()
    if broken():
        pytest.fail('broken')
";
        let t = &parse(src)[0];
        assert_eq!(t.helper_assertion_count, 4);
        assert_eq!(t.assertion_count, 0);
    }

    #[test]
    fn non_assertion_library_calls_are_not_helpers() {
        // `np.allclose` returns a bool; `makeDataFrame` builds data; a
        // `testing` module of your own is not a known library; a bare
        // `warns` that no import binds is not pytest's.
        let src = "\
import numpy as np
import pandas as pd
import myproj.testing

def test_a():
    np.allclose(a, b)
    pd.testing.makeDataFrame()
    myproj.testing.assert_ok(a)
    with warns(UserWarning):
        warn()
";
        let t = &parse(src)[0];
        assert_eq!(t.helper_assertion_count, 0);
        assert!(t.verifies_nothing());
    }

    #[test]
    fn same_file_function_with_a_real_assertion_is_a_helper() {
        let src = "\
import numpy as np

def check_total(cart, expected):
    assert cart.total == expected

def check_close(a, b):
    np.testing.assert_allclose(a, b)

def check_called(m):
    m.assert_called_once()

def build():
    return Cart()

def test_a():
    cart = build()
    check_total(cart, 1)
    check_close(cart.total, 1.0)
    check_called(m)
";
        let t = &parse(src)[0];
        // `check_called` asserts only on the mock and `build` asserts
        // nothing: neither is verification.
        assert_eq!(t.helper_assertion_count, 2);
        assert!(!t.verifies_nothing());
    }

    #[test]
    fn helper_indirection_is_followed_one_level_only() {
        let src = "\
def inner(x):
    assert x

def outer(x):
    inner(x)

def test_a():
    outer(1)
";
        let t = &parse(src)[0];
        assert_eq!(t.helper_assertion_count, 0);
        assert!(t.verifies_nothing());
    }

    #[test]
    fn same_class_method_with_a_real_assertion_is_a_helper() {
        let src = "\
class TestX(unittest.TestCase):
    def _check(self, value):
        assert value == 1

    def assert_valid(self, value):
        self.assertTrue(value.ok)

    def _setup(self):
        return 1

    def test_a(self):
        v = self._setup()
        self._check(v)
        self.assert_valid(v)

class TestY:
    def test_b(self):
        self._check(1)
";
        let recs = parse(src);
        assert_eq!(recs[0].helper_assertion_count, 2);
        assert_eq!(recs[0].assertion_count, 0);
        // Another class's method of the same name is not this class's.
        assert_eq!(recs[1].helper_assertion_count, 0);
    }

    #[test]
    fn a_parameter_shadowing_a_helper_name_is_not_the_helper() {
        let src = "\
def check(x):
    assert x

def test_a(check):
    check(1)
";
        assert_eq!(parse(src)[0].helper_assertion_count, 0);
    }

    #[test]
    fn a_helper_beside_mock_assertions_disqualifies_mock_only() {
        let src = "\
def check_total(cart, expected):
    assert cart.total == expected

def test_a():
    cart = run(m)
    m.assert_called_once()
    check_total(cart, 1)
";
        let t = &parse(src)[0];
        assert_eq!(t.assertion_count, 1);
        assert_eq!(t.mock_assertion_count, 1);
        assert_eq!(t.helper_assertion_count, 1);
        assert!(!t.only_asserts_on_mock);
    }

    // ---- Collection: unittest subclasses and nested classes ----

    fn nodeids(src: &str) -> Vec<String> {
        parse(src).into_iter().map(|t| t.nodeid).collect()
    }

    #[test]
    fn unittest_subclasses_are_collected_whatever_their_name() {
        let src = "\
import unittest
from unittest import TestCase, IsolatedAsyncioTestCase as AsyncCase

class CartTests(unittest.TestCase):
    def test_a(self):
        self.assertEqual(1, 1)

    def testLegacyName(self):
        self.assertTrue(True)

    def helper(self):
        pass

class AsyncCartChecks(AsyncCase):
    async def test_b(self):
        self.assertTrue(True)

class PlainChecks(TestCase):
    def test_c(self):
        self.assertTrue(True)
";
        assert_eq!(
            nodeids(src),
            [
                "synthetic.py::CartTests::test_a",
                "synthetic.py::CartTests::testLegacyName",
                "synthetic.py::AsyncCartChecks::test_b",
                "synthetic.py::PlainChecks::test_c",
            ]
        );
    }

    #[test]
    fn same_file_base_class_chains_reach_test_case() {
        let src = "\
import unittest

class BaseCase(unittest.TestCase):
    def setUp(self):
        self.x = 1

class MidCase(BaseCase):
    pass

class LeafChecks(MidCase, SomeMixin):
    def test_x(self):
        self.assertEqual(self.x, 1)
";
        assert_eq!(nodeids(src), ["synthetic.py::LeafChecks::test_x"]);
    }

    #[test]
    fn unrelated_base_classes_are_not_test_cases() {
        let src = "\
from myproj import TestCase

class Checks(TestCase):
    def test_x(self):
        assert True

class Other(object):
    def test_y(self):
        assert True
";
        assert!(nodeids(src).is_empty());
    }

    #[test]
    fn nested_test_classes_are_collected_with_joined_nodeids() {
        let src = "\
class TestOuter:
    def test_a(self):
        assert True

    class TestInner:
        def test_b(self):
            assert True

        class TestDeep:
            def test_c(self):
                assert True

    class Helper:
        def test_d(self):
            assert True

class Other:
    class TestHidden:
        def test_e(self):
            assert True
";
        assert_eq!(
            nodeids(src),
            [
                "synthetic.py::TestOuter::test_a",
                "synthetic.py::TestOuter::TestInner::test_b",
                "synthetic.py::TestOuter::TestInner::TestDeep::test_c",
            ]
        );
    }

    #[test]
    fn nested_class_has_its_own_method_helpers() {
        let src = "\
class TestOuter:
    def _check(self, v):
        assert v

    class TestInner:
        def test_b(self):
            self._check(1)
";
        let recs = parse(src);
        assert_eq!(recs[0].nodeid, "synthetic.py::TestOuter::TestInner::test_b");
        assert_eq!(recs[0].helper_assertion_count, 0, "outer methods are not inner's");
    }

    // ---- Review regressions (collection, shadowing, nested defs) ----

    #[test]
    fn classes_nested_in_a_test_case_are_not_collected() {
        // pytest's unittest collector yields only loader test names; it
        // never recurses into nested classes the way the `Class` collector
        // does.
        let src = "\
import unittest

class CartChecks(unittest.TestCase):
    def test_a(self):
        self.assertTrue(True)

    class TestInner:
        def test_phantom(self):
            assert True
";
        assert_eq!(nodeids(src), ["synthetic.py::CartChecks::test_a"]);
    }

    #[test]
    fn locally_bound_mock_api_names_are_not_the_mock_api() {
        // A fixture parameter, a module-level def and a module-level class
        // named like Mock-API exports are the test's own objects.
        let src = "\
class Mock:
    pass

def test_param(patch):
    patch('a.b')
    patch('a.c')
    patch('a.d')
    assert True

def test_module_class():
    a = Mock()
    assert a
";
        let recs = parse(src);
        for t in &recs {
            assert_eq!(t.mock_construction_count, 0, "{}", t.nodeid);
            assert_eq!(t.patch_call_count, 0, "{}", t.nodeid);
        }
    }

    #[test]
    fn a_local_rebinding_shadows_a_helper() {
        let src = "\
def check(x):
    assert x

def test_lambda():
    check = lambda x: None
    check(1)

def test_nested_def():
    def check(x):
        return x
    check(1)

def test_loop():
    for check in handlers:
        check(1)
";
        for t in parse(src) {
            assert_eq!(t.helper_assertion_count, 0, "{}", t.nodeid);
            assert!(t.verifies_nothing(), "{}", t.nodeid);
        }
    }

    #[test]
    fn a_helper_call_inside_a_nested_def_is_not_credited() {
        // Like external verification: the test may never invoke `inner`.
        let src = "\
import pytest

def check(x):
    assert x

def test_closure():
    def inner():
        check(1)
        pytest.fail('x')
    run(inner)
";
        let t = &parse(src)[0];
        assert_eq!(t.helper_assertion_count, 0);
        assert!(t.verifies_nothing());
    }

    #[test]
    fn warning_blocks_count_once_per_statement() {
        let src = "\
import pytest

def test_a():
    with pytest.warns(UserWarning) as record:
        warn()
    with pytest.warns(UserWarning), pytest.warns(DeprecationWarning):
        warn()
";
        assert_eq!(parse(src)[0].helper_assertion_count, 2);
    }

    // ---- Same-file base classes (issue #34) ----

    #[test]
    fn assert_helper_on_a_same_file_base_is_credited() {
        let src = "\
from unittest import TestCase

class Base(TestCase):
    def check_one(self, x):
        self.assertEqual(x, 1)

class Checks(Base):
    def test_it(self):
        self.check_one(1)
";
        let recs = parse(src);
        assert_eq!(nodeids(src), ["synthetic.py::Checks::test_it"]);
        assert_eq!(recs[0].assertion_count, 0);
        assert_eq!(recs[0].helper_assertion_count, 1);
        assert!(!recs[0].verifies_nothing());
    }

    #[test]
    fn assert_helper_on_a_mixin_base_is_credited() {
        let src = "\
class _Checks:
    def _check(self, v):
        assert v

class TestA(_Checks):
    def test_a(self):
        self._check(1)
";
        assert_eq!(parse(src)[0].helper_assertion_count, 1);
    }

    #[test]
    fn helper_resolves_through_a_grandparent() {
        let src = "\
class _Root:
    def _check(self, v):
        assert v

class _Mid(_Root):
    pass

class TestA(_Mid):
    def test_a(self):
        self._check(1)
";
        assert_eq!(parse(src)[0].helper_assertion_count, 1);
    }

    #[test]
    fn non_asserting_override_hides_the_base_helper() {
        let src = "\
class _Base:
    def _check(self, v):
        assert v

class TestA(_Base):
    def _check(self, v):
        return v

    def test_a(self):
        self._check(1)
";
        assert_eq!(parse(src)[0].helper_assertion_count, 0);
    }

    #[test]
    fn test_methods_inherited_from_a_same_file_base_are_collected() {
        let src = "\
class _Contract:
    def test_roundtrip(self):
        assert self.make().roundtrip()

class TestA(_Contract):
    def make(self):
        return A()

class TestB(_Contract):
    def make(self):
        return B()

    def test_b_only(self):
        assert True
";
        let recs = parse(src);
        assert_eq!(
            nodeids(src),
            [
                "synthetic.py::TestA::test_roundtrip",
                "synthetic.py::TestB::test_roundtrip",
                "synthetic.py::TestB::test_b_only",
            ]
        );
        assert_eq!(recs[0].line, 2, "inherited test keeps the base's line");
        assert_eq!(recs[0].assertion_count, 1);
    }

    #[test]
    fn a_test_base_is_collected_itself_and_in_each_subclass() {
        let src = "\
import unittest

class BaseTests(unittest.TestCase):
    def test_shared(self):
        self.assertTrue(True)

class Sub(BaseTests):
    def testOwn(self):
        self.assertTrue(True)
";
        assert_eq!(
            nodeids(src),
            [
                "synthetic.py::BaseTests::test_shared",
                "synthetic.py::Sub::test_shared",
                "synthetic.py::Sub::testOwn",
            ]
        );
    }

    #[test]
    fn an_overridden_test_method_is_collected_once_from_the_subclass() {
        let src = "\
class _Base:
    def test_a(self):
        assert True

class TestA(_Base):
    def test_a(self):
        pass
";
        let recs = parse(src);
        assert_eq!(nodeids(src), ["synthetic.py::TestA::test_a"]);
        assert_eq!(recs[0].line, 6);
        assert!(recs[0].verifies_nothing());
    }

    #[test]
    fn inherited_tests_use_the_leaf_class_prefix() {
        // `testLegacy` is a unittest name: collected in the TestCase leaf,
        // not in a pytest-style `Test*` leaf.
        let src = "\
import unittest

class _Mixin:
    def testLegacy(self):
        assert True

class Case(_Mixin, unittest.TestCase):
    pass

class TestPlain(_Mixin):
    pass
";
        assert_eq!(nodeids(src), ["synthetic.py::Case::testLegacy"]);
    }

    #[test]
    fn setup_patches_on_a_base_shadow_inherited_tests() {
        let src = "\
import subprocess
from unittest import mock

class _Base:
    def setup_method(self):
        self.p = mock.patch('subprocess.run')
        self.p.start()

class TestA(_Base):
    def test_a(self):
        subprocess.run(['x'], check=True)
";
        assert_eq!(parse(src)[0].external_verification_count, 0);
    }

    #[test]
    fn bases_bound_later_or_imported_are_not_followed() {
        // `A(B)` names a `B` bound only later (a NameError at import), so
        // the chain stops at `A`; `Remote` is imported and never followed.
        let src = "\
from elsewhere import Remote

class A(B):
    def test_a(self):
        assert True

class B(A):
    def _remote_check(self):
        assert True

class TestC(Remote, A):
    def test_c(self):
        self._remote_check()
";
        let recs = parse(src);
        assert_eq!(nodeids(src), ["synthetic.py::TestC::test_a", "synthetic.py::TestC::test_c"]);
        assert_eq!(recs[1].helper_assertion_count, 0);
    }

    #[test]
    fn a_class_extending_its_own_earlier_binding_inherits_from_it() {
        let src = "\
class TestX:
    def test_first(self):
        assert True

class TestX(TestX):
    def test_second(self):
        assert True
";
        assert_eq!(
            nodeids(src),
            [
                "synthetic.py::TestX::test_first",
                "synthetic.py::TestX::test_first",
                "synthetic.py::TestX::test_second",
            ]
        );
    }

    #[test]
    fn multi_level_inheritance_emits_the_farthest_base_first() {
        let src = "\
class _Root:
    def test_root(self):
        assert True

class _Mid(_Root):
    def test_mid(self):
        assert True

class TestLeaf(_Mid):
    def test_leaf(self):
        assert True
";
        assert_eq!(
            nodeids(src),
            [
                "synthetic.py::TestLeaf::test_root",
                "synthetic.py::TestLeaf::test_mid",
                "synthetic.py::TestLeaf::test_leaf",
            ]
        );
    }

    #[test]
    fn a_test_case_leaf_collects_unittest_names_from_a_pytest_style_base() {
        let src = "\
import unittest

class TestShared:
    def testCamel(self):
        assert True

    def test_snake(self):
        assert True

class Case(TestShared, unittest.TestCase):
    pass
";
        assert_eq!(
            nodeids(src),
            [
                "synthetic.py::TestShared::test_snake",
                "synthetic.py::Case::testCamel",
                "synthetic.py::Case::test_snake",
            ]
        );
    }

    #[test]
    fn a_nested_class_inherits_from_a_module_level_base() {
        let src = "\
class _Contract:
    def _check(self, v):
        assert v

    def test_contract(self):
        assert True

class TestOuter:
    class TestInner(_Contract):
        def test_inner(self):
            self._check(1)
";
        let recs = parse(src);
        assert_eq!(
            nodeids(src),
            [
                "synthetic.py::TestOuter::TestInner::test_contract",
                "synthetic.py::TestOuter::TestInner::test_inner",
            ]
        );
        assert_eq!(recs[1].helper_assertion_count, 1);
    }

    #[test]
    fn a_non_function_binding_hides_an_inherited_test() {
        let src = "\
class _Base:
    def test_d(self):
        assert True

    def test_kept(self):
        assert True

class TestDisabled(_Base):
    test_d = None
";
        assert_eq!(nodeids(src), ["synthetic.py::TestDisabled::test_kept"]);
    }

    #[test]
    fn a_base_class_patch_does_not_reach_methods_the_leaf_defines() {
        // `mock.patch` as a class decorator wraps only the methods its own
        // class has when it runs; `test_leaf` calls the real `run`.
        let src = "\
import subprocess
from unittest import mock

@mock.patch('subprocess.run')
class _Base:
    def test_base(self, m):
        subprocess.run(['x'], check=True)

class TestLeaf(_Base):
    def test_leaf(self):
        subprocess.run(['x'], check=True)
";
        let recs = parse(src);
        assert_eq!(
            nodeids(src),
            ["synthetic.py::TestLeaf::test_base", "synthetic.py::TestLeaf::test_leaf"]
        );
        assert_eq!(recs[0].external_verification_count, 0, "base method is patched");
        assert_eq!(recs[1].external_verification_count, 1, "leaf method is not");
    }

    #[test]
    fn a_leaf_class_patch_reaches_inherited_methods() {
        let src = "\
import subprocess
from unittest import mock

class _Base:
    def test_base(self, m):
        subprocess.run(['x'], check=True)

@mock.patch('subprocess.run')
class TestLeaf(_Base):
    pass
";
        assert_eq!(parse(src)[0].external_verification_count, 0);
    }

    #[test]
    fn a_setup_override_without_super_drops_the_base_patches() {
        let src = "\
import subprocess
from unittest import mock

class _Base:
    def setup_method(self):
        self.p = mock.patch('subprocess.run')
        self.p.start()

class TestOverride(_Base):
    def setup_method(self):
        pass

    def test_o(self):
        subprocess.run(['x'], check=True)

class TestChained(_Base):
    def setup_method(self):
        super().setup_method()

    def test_c(self):
        subprocess.run(['x'], check=True)
";
        let recs = parse(src);
        assert_eq!(recs[0].nodeid, "synthetic.py::TestOverride::test_o");
        assert_eq!(recs[0].external_verification_count, 1);
        assert_eq!(recs[1].nodeid, "synthetic.py::TestChained::test_c");
        assert_eq!(recs[1].external_verification_count, 0);
    }
}
