//! Static count of the cases pytest generates from `parametrize` marks.
//!
//! A test function's `static_case_count` is the product of every
//! `@pytest.mark.parametrize(...)` stacked on it, times the factor its
//! enclosing scopes contribute: `parametrize` decorators on the enclosing
//! classes (and their same-file bases), and `pytestmark = ...` assignments
//! in those class bodies or at module level.
//!
//! One mark's factor is the length of its `argvalues` argument, counted
//! only when the argument is visible in the source:
//!
//! * a list or tuple literal — one case per element, whatever the element
//!   is (`pytest.param(...)`, a tuple row for `"a,b"` multi-name marks, a
//!   bare value);
//! * a name bound exactly once at module level to such a literal (or to
//!   another such name).
//!
//! Anything else — a comprehension, a call, a splat inside the literal, a
//! name bound twice or not at all — makes the mark unresolvable, and the
//! whole count `None`. A count is never guessed: a function with no
//! `parametrize` at all counts 1, and a function with one we cannot read
//! counts `None`. A `parametrize` mark reached only through a variable
//! (`@my_grid`, `pytestmark = GRID`) is not visible here and is not counted.
//!
//! A name is read only when nothing else at module level touches it: a
//! second assignment, `ROWS += ...`, `ROWS.append(...)`, `ROWS[0] = ...`, a
//! `for`, `import`, `def` or `class` binding the same name, anywhere outside
//! a function or class body, makes it unreadable. A name a class body binds
//! is not read either for marks evaluated in that class (pytest would see the
//! class's own binding, which is not followed).
//!
//! An empty `argvalues` literal yields factor 1, since pytest still collects
//! one (skipped) item for it.

use std::collections::{BTreeMap, BTreeSet};

use tree_sitter::Node;

use crate::parser::attribute_chain_text;

/// How many assignments may be followed from a name to its literal
/// (`GRID = ROWS`, `ROWS = [...]`). Guards against cycles.
const MAX_ALIAS_DEPTH: usize = 8;

/// Module-level names bound by exactly one plain `NAME = <expr>` assignment
/// and touched by nothing else at module level, with the value they are
/// bound to.
#[derive(Default)]
pub struct ModuleConstants<'t> {
    bindings: BTreeMap<String, Node<'t>>,
}

impl<'t> ModuleConstants<'t> {
    /// Collect the module's readable top-level `NAME = <expr>` bindings.
    pub fn collect(module: Node<'t>, source: &[u8]) -> Self {
        let mut touches: BTreeMap<String, usize> = BTreeMap::new();
        let mut cursor = module.walk();
        for stmt in module.children(&mut cursor) {
            let mut names = Vec::new();
            touched_names(stmt, source, &mut names);
            for name in names {
                *touches.entry(name).or_default() += 1;
            }
        }
        let mut bindings = BTreeMap::new();
        let mut cursor = module.walk();
        for stmt in module.children(&mut cursor) {
            let Some((name, value)) = plain_assignment(stmt, source) else {
                continue;
            };
            if touches.get(name) == Some(&1) {
                bindings.insert(name.to_string(), value);
            }
        }
        Self { bindings }
    }

    fn value_of(&self, name: &str) -> Option<Node<'t>> {
        self.bindings.get(name).copied()
    }
}

/// `NAME = <expr>` as a statement of its own: the name and the value.
fn plain_assignment<'t, 's>(stmt: Node<'t>, source: &'s [u8]) -> Option<(&'s str, Node<'t>)> {
    if stmt.kind() != "expression_statement" {
        return None;
    }
    let assign = stmt.named_child(0).filter(|a| a.kind() == "assignment")?;
    let target = assign.child_by_field_name("left").filter(|t| t.kind() == "identifier")?;
    let value = assign.child_by_field_name("right")?;
    Some((target.utf8_text(source).ok()?, value))
}

/// Names bound by any statement directly in a body (a class body): the
/// names whose value there is not the module's.
pub fn body_bindings(body: Node<'_>, source: &[u8]) -> BTreeSet<String> {
    let mut names = Vec::new();
    let mut cursor = body.walk();
    for stmt in body.children(&mut cursor) {
        touched_names(stmt, source, &mut names);
    }
    names.into_iter().collect()
}

/// Every name `node` binds or mutates in its own scope, once per touch:
/// assignment, augmented-assignment, `for` and `del` targets (every
/// identifier in them, so `ROWS[0] = ...` touches `ROWS`), the receiver of a
/// method call (`ROWS.append(...)`), walrus targets, imported names, and the
/// names of `def`s and `class`es. Function and class bodies are not entered.
fn touched_names(node: Node<'_>, source: &[u8], out: &mut Vec<String>) {
    match node.kind() {
        "function_definition" | "class_definition" => {
            if let Some(name) = node.child_by_field_name("name") {
                identifiers(name, source, out);
            }
            return;
        }
        "lambda" => return,
        "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
            if let Some(left) = node.child_by_field_name("left") {
                identifiers(left, source, out);
            }
        }
        "named_expression" => {
            if let Some(name) = node.child_by_field_name("name") {
                identifiers(name, source, out);
            }
        }
        "delete_statement" | "import_statement" | "import_from_statement" => {
            identifiers(node, source, out);
            return;
        }
        "call" => {
            let receiver = node
                .child_by_field_name("function")
                .filter(|f| f.kind() == "attribute")
                .and_then(|f| f.child_by_field_name("object"))
                .filter(|o| o.kind() == "identifier");
            if let Some(receiver) = receiver {
                identifiers(receiver, source, out);
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        touched_names(child, source, out);
    }
}

/// Every identifier in `node`'s subtree.
fn identifiers(node: Node<'_>, source: &[u8], out: &mut Vec<String>) {
    if node.kind() == "identifier" {
        if let Ok(text) = node.utf8_text(source) {
            out.push(text.to_string());
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        identifiers(child, source, out);
    }
}

/// Where a mark's names are looked up: the module's constants, minus the
/// names the scope it is evaluated in binds itself.
#[derive(Clone, Copy)]
pub struct Scope<'a> {
    pub consts: &'a ModuleConstants<'a>,
    /// Names bound in the class body the mark is evaluated in; empty at
    /// module level.
    pub shadowed: &'a BTreeSet<String>,
}

/// Multiply two optional factors: unresolvable on either side stays
/// unresolvable.
pub fn combine(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    Some(a?.saturating_mul(b?))
}

/// The case factor of the `parametrize` decorators on a
/// `decorated_definition` (a test function or a class). 1 when there is
/// none.
pub fn decorators_factor(
    decorated: Option<Node<'_>>,
    source: &[u8],
    scope: Scope<'_>,
) -> Option<u64> {
    let Some(decorated) = decorated else {
        return Some(1);
    };
    let mut cursor = decorated.walk();
    let factor = decorated
        .children(&mut cursor)
        .filter(|c| c.kind() == "decorator")
        .filter_map(|d| d.named_child(0))
        .try_fold(1_u64, |acc, expr| Some(acc.saturating_mul(mark_factor(expr, source, scope)?)));
    factor
}

/// The case factor of the `pytestmark` directly in `body` (a module, or a
/// class body): its last plain assignment wins, as in Python. 1 when there
/// is none; `None` when it is extended in place (`pytestmark += [...]`).
pub fn pytestmark_factor(body: Node<'_>, source: &[u8], scope: Scope<'_>) -> Option<u64> {
    let mut factor = Some(1);
    let mut cursor = body.walk();
    for stmt in body.children(&mut cursor) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let Some(assign) = stmt.named_child(0) else {
            continue;
        };
        let is_pytestmark = assign
            .child_by_field_name("left")
            .and_then(|l| l.utf8_text(source).ok())
            .is_some_and(|l| l == "pytestmark");
        if !is_pytestmark {
            continue;
        }
        if assign.kind() == "augmented_assignment" {
            factor = None;
            continue;
        }
        let Some(value) =
            assign.child_by_field_name("right").filter(|_| assign.kind() == "assignment")
        else {
            continue;
        };
        let marks: Vec<Node<'_>> = match value.kind() {
            "list" | "tuple" => named_elements(value),
            _ => vec![value],
        };
        factor = marks.into_iter().try_fold(1_u64, |acc, mark| {
            Some(acc.saturating_mul(mark_factor(mark, source, scope)?))
        });
    }
    factor
}

/// The factor one mark expression contributes: its case count when it is a
/// `parametrize` call, 1 when it is any other mark (or any expression that
/// does not name `parametrize`), `None` when it is a `parametrize` whose
/// cases are not visible.
fn mark_factor(expr: Node<'_>, source: &[u8], scope: Scope<'_>) -> Option<u64> {
    let (callee, args) = if expr.kind() == "call" {
        (expr.child_by_field_name("function"), expr.child_by_field_name("arguments"))
    } else {
        (Some(expr), None)
    };
    let names_parametrize = callee
        .and_then(|c| attribute_chain_text(c, source))
        .is_some_and(|chain| chain == "parametrize" || chain.ends_with(".parametrize"));
    if !names_parametrize {
        return Some(1);
    }
    let argvalues = argvalues_node(args?, source)?;
    count_values(argvalues, source, scope, 0)
}

/// The `argvalues` argument of a `parametrize(...)` call: the second
/// positional argument, or the `argvalues=` keyword. `None` when the call
/// splats its arguments, since the position is then unknown.
fn argvalues_node<'t>(args: Node<'t>, source: &[u8]) -> Option<Node<'t>> {
    let mut positional = 0;
    for arg in named_elements(args) {
        match arg.kind() {
            "list_splat" | "dictionary_splat" => return None,
            "keyword_argument" => {
                let is_argvalues = arg
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source).ok())
                    .is_some_and(|n| n == "argvalues");
                if is_argvalues {
                    return arg.child_by_field_name("value");
                }
            }
            _ => {
                if positional == 1 {
                    return Some(arg);
                }
                positional += 1;
            }
        }
    }
    None
}

/// Number of cases an `argvalues` expression yields, when it is visible.
fn count_values(node: Node<'_>, source: &[u8], scope: Scope<'_>, depth: usize) -> Option<u64> {
    match node.kind() {
        "list" | "tuple" => {
            let elements = named_elements(node);
            if elements.iter().any(|e| matches!(e.kind(), "list_splat" | "dictionary_splat")) {
                return None;
            }
            Some((elements.len() as u64).max(1))
        }
        "parenthesized_expression" => {
            let inner = named_elements(node).into_iter().next()?;
            count_values(inner, source, scope, depth)
        }
        "identifier" if depth < MAX_ALIAS_DEPTH => {
            let name = node.utf8_text(source).ok()?;
            // Only the first name is looked up in the mark's own scope; the
            // value it resolves to was evaluated at module level.
            if depth == 0 && scope.shadowed.contains(name) {
                return None;
            }
            count_values(scope.consts.value_of(name)?, source, scope, depth + 1)
        }
        _ => None,
    }
}

/// Named children of `node`, comments left out.
fn named_elements(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).filter(|c| c.kind() != "comment").collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::parser::parse_python_file;

    /// `static_case_count` of the test named `name` in `source`.
    fn count(source: &str, name: &str) -> Option<u64> {
        let parsed = parse_python_file(source, Path::new("tests/test_x.py")).expect("parse");
        parsed
            .test_functions
            .iter()
            .find(|t| t.nodeid.ends_with(&format!("::{name}")))
            .unwrap_or_else(|| panic!("no test {name}"))
            .static_case_count
    }

    #[test]
    fn a_function_without_parametrize_counts_one() {
        assert_eq!(count("def test_a():\n    assert 1\n", "test_a"), Some(1));
    }

    #[test]
    fn stacked_literal_decorators_multiply() {
        let src = r#"
import pytest

@pytest.mark.parametrize("a", [1, 2, 3, 4])
@pytest.mark.parametrize("b", (1, 2, 3, 4))
@pytest.mark.parametrize("c", [pytest.param(1, id="one"), 2, 3, 4])
def test_grid(a, b, c):
    assert a
"#;
        assert_eq!(count(src, "test_grid"), Some(64));
    }

    #[test]
    fn multi_name_marks_count_rows_not_names() {
        let src = r#"
import pytest

@pytest.mark.parametrize("a,b", [(1, 2), (3, 4), (5, 6)])
@pytest.mark.parametrize(("x", "y"), [(1, 2), (3, 4)])
def test_rows(a, b, x, y):
    assert a
"#;
        assert_eq!(count(src, "test_rows"), Some(6));
    }

    #[test]
    fn same_module_constants_resolve_through_aliases() {
        let src = r#"
import pytest

ROWS = [1, 2, 3]
GRID = ROWS

@pytest.mark.parametrize("a", GRID)
@pytest.mark.parametrize(argnames="b", argvalues=(1, 2))
def test_const(a, b):
    assert a
"#;
        assert_eq!(count(src, "test_const"), Some(6));
    }

    #[test]
    fn imported_names_from_mark_are_recognised() {
        let src = r#"
from pytest import mark

@mark.parametrize("a", [1, 2])
def test_mark(a):
    assert a
"#;
        assert_eq!(count(src, "test_mark"), Some(2));
    }

    #[test]
    fn non_literal_argvalues_make_the_count_null() {
        let src = r#"
import pytest

ROWS = [1, 2]
ROWS += [3]
EXTRA = [9]

@pytest.mark.parametrize("a", [x for x in range(3)])
def test_comprehension(a):
    assert a

@pytest.mark.parametrize("a", range(3))
def test_call(a):
    assert a

@pytest.mark.parametrize("a", [*EXTRA, 2])
def test_splat(a):
    assert a

@pytest.mark.parametrize("a", ROWS)
def test_rebound(a):
    assert a

@pytest.mark.parametrize("a", UNKNOWN)
def test_unknown(a):
    assert a

@pytest.mark.parametrize("a", [1, 2])
@pytest.mark.parametrize("b", load_cases())
def test_one_of_two_unknown(a, b):
    assert a
"#;
        for name in [
            "test_comprehension",
            "test_call",
            "test_splat",
            "test_rebound",
            "test_unknown",
            "test_one_of_two_unknown",
        ] {
            assert_eq!(count(src, name), None, "{name} must not guess a count");
        }
    }

    #[test]
    fn other_marks_do_not_change_the_count() {
        let src = r#"
import pytest

@pytest.mark.slow
@pytest.mark.skipif(True, reason="x")
@pytest.mark.parametrize("a", [1, 2])
def test_marked(a):
    assert a
"#;
        assert_eq!(count(src, "test_marked"), Some(2));
    }

    #[test]
    fn class_level_parametrize_multiplies_every_method() {
        let src = r#"
import pytest

pytestmark = [pytest.mark.slow, pytest.mark.parametrize("m", [1, 2])]

@pytest.mark.parametrize("a", [1, 2, 3])
class TestGrid:
    @pytest.mark.parametrize("b", [1, 2])
    def test_inner(self, a, b, m):
        assert a

    def test_plain(self, a, m):
        assert a

    class TestNested:
        pytestmark = pytest.mark.parametrize("c", [1, 2, 3, 4, 5])

        def test_deep(self, a, c, m):
            assert a

def test_module_level(m):
    assert m
"#;
        assert_eq!(count(src, "test_inner"), Some(12));
        assert_eq!(count(src, "test_plain"), Some(6));
        assert_eq!(count(src, "test_deep"), Some(30));
        assert_eq!(count(src, "test_module_level"), Some(2));
    }

    #[test]
    fn base_class_parametrize_reaches_the_subclass() {
        let src = r#"
import pytest

@pytest.mark.parametrize("a", [1, 2])
class TestBase:
    def test_inherited(self, a):
        assert a

class TestLeaf(TestBase):
    pass
"#;
        let parsed = parse_python_file(src, Path::new("tests/test_x.py")).expect("parse");
        let leaf = parsed
            .test_functions
            .iter()
            .find(|t| t.nodeid == "tests/test_x.py::TestLeaf::test_inherited")
            .expect("inherited test collected on the leaf");
        assert_eq!(leaf.static_case_count, Some(2));
    }

    #[test]
    fn a_constant_touched_elsewhere_at_module_level_is_not_read() {
        let src = r#"
import pytest

APPENDED = [1, 2]
APPENDED.append(3)
SLICED = [1, 2]
SLICED[0:0] = [0]
LOOPED = [1, 2]
for LOOPED in ([1],):
    pass
GUARDED = [1, 2]
if True:
    GUARDED = [1, 2, 3]
CYCLE_A = CYCLE_B
CYCLE_B = CYCLE_A

@pytest.mark.parametrize("a", APPENDED)
def test_appended(a):
    assert a

@pytest.mark.parametrize("a", SLICED)
def test_sliced(a):
    assert a

@pytest.mark.parametrize("a", LOOPED)
def test_looped(a):
    assert a

@pytest.mark.parametrize("a", GUARDED)
def test_guarded(a):
    assert a

@pytest.mark.parametrize("a", CYCLE_A)
def test_cycle(a):
    assert a
"#;
        for name in ["test_appended", "test_sliced", "test_looped", "test_guarded", "test_cycle"] {
            assert_eq!(count(src, name), None, "{name} must not guess a count");
        }
    }

    #[test]
    fn the_last_pytestmark_wins() {
        let src = r#"
import pytest

pytestmark = pytest.mark.parametrize("a", [1, 2])
pytestmark = pytest.mark.parametrize("a", [1, 2, 3])

def test_m(a):
    assert a
"#;
        assert_eq!(count(src, "test_m"), Some(3));
        let extended = "import pytest\n\npytestmark = []\npytestmark += [pytest.mark.parametrize('a', [1])]\n\ndef test_m(a):\n    pass\n";
        assert_eq!(count(extended, "test_m"), None);
    }

    #[test]
    fn a_class_binding_shadows_the_module_constant() {
        let src = r#"
import pytest

K = [1, 2, 3, 4]

class TestK:
    K = [1]

    @pytest.mark.parametrize("k", K)
    def test_k(self, k):
        assert k

class TestModuleK:
    @pytest.mark.parametrize("k", K)
    def test_k(self, k):
        assert k
"#;
        let parsed = parse_python_file(src, Path::new("tests/test_x.py")).expect("parse");
        let by_id = |id: &str| {
            parsed.test_functions.iter().find(|t| t.nodeid == id).expect("test").static_case_count
        };
        assert_eq!(by_id("tests/test_x.py::TestK::test_k"), None);
        assert_eq!(by_id("tests/test_x.py::TestModuleK::test_k"), Some(4));
    }

    #[test]
    fn unreadable_call_shapes_make_the_count_null() {
        let src = r#"
import pytest

ARGS = ("a", [1, 2])

@pytest.mark.parametrize(*ARGS)
def test_splat_args(a):
    assert a

@pytest.mark.parametrize
def test_bare(a):
    assert a

@pytest.mark.parametrize("a", ([1, 2, 3]))
def test_parenthesised(a):
    assert a
"#;
        assert_eq!(count(src, "test_splat_args"), None);
        assert_eq!(count(src, "test_bare"), None);
        assert_eq!(count(src, "test_parenthesised"), Some(3));
    }

    #[test]
    fn empty_argvalues_still_yield_one_item() {
        let src = "import pytest\n\n@pytest.mark.parametrize('a', [])\ndef test_e(a):\n    pass\n";
        assert_eq!(count(src, "test_e"), Some(1));
    }
}
