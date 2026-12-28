//! Flow-sensitive non-null narrowing: which member accesses have a receiver that
//! an earlier check already proved to be non-null.
//!
//! One top-down pass carries the proven paths into each region a condition
//! guards, so no node ever walks back up the tree.

use std::collections::{BTreeSet, HashSet};
use std::rc::Rc;

use tree_sitter::Node;

use crate::node_ext::NodeExt;
use crate::queries::{
    KIND_ASSIGNMENT, KIND_BANG, KIND_BANG_BANG, KIND_BINDING_PATTERN_KIND, KIND_CALL_EXPR,
    KIND_CALL_SUFFIX, KIND_CHECK_EXPR, KIND_CLASS_PARAM, KIND_COLON_COLON, KIND_CONJUNCTION_EXPR,
    KIND_CONTROL_STRUCTURE_BODY, KIND_DIRECTLY_ASSIGNABLE_EXPRESSION, KIND_DISJUNCTION_EXPR,
    KIND_ELVIS_EXPR, KIND_EQUALITY_EXPRESSION, KIND_FOR_STMT, KIND_FUN_DECL, KIND_FUN_VALUE_PARAMS,
    KIND_GETTER, KIND_IF_EXPR, KIND_JUMP_EXPR, KIND_KW_IS, KIND_KW_IS_NOT, KIND_KW_SAFE_CALL,
    KIND_LAMBDA_LIT, KIND_LAMBDA_PARAMS, KIND_NAV_EXPR, KIND_NAV_SUFFIX, KIND_NOT_EQUAL,
    KIND_NOT_IDENTICAL, KIND_NULLABLE_TYPE, KIND_NULL_LITERAL, KIND_PARENTHESIZED_EXPR,
    KIND_POSTFIX_EXPRESSION, KIND_PREFIX_EXPR, KIND_PROP_DECL, KIND_SIMPLE_IDENT, KIND_STATEMENTS,
    KIND_VALUE_ARG, KIND_VALUE_ARGS, KIND_VAR_DECL, KIND_WHILE_STATEMENT,
};
use crate::util::MAX_CST_DESCENT_DEPTH;

/// Paths such as `account` or `account.value` that are known to be non-null.
type Proven = BTreeSet<String>;

/// The `navigation_expression` nodes of one tree whose receiver is proven non-null.
pub(crate) struct NullNarrowing {
    narrowed: HashSet<usize>,
}

impl NullNarrowing {
    pub(crate) fn of(root: Node, bytes: &[u8]) -> Self {
        let flow = Flow::new(root, bytes);
        let mut narrowed = HashSet::new();
        let mut pending = vec![(root, Rc::new(Proven::new()))];
        while let Some((node, proven)) = pending.pop() {
            let receiver_is_proven = !proven.is_empty()
                && node.kind() == KIND_NAV_EXPR
                && node
                    .named_child(0)
                    .and_then(|receiver| flow.path(receiver))
                    .is_some_and(|path| proven.contains(&path));
            if receiver_is_proven {
                narrowed.insert(node.id());
            }
            let visible = flow.without_rebound(node, proven);
            flow.enter_children(node, visible, &mut pending);
        }
        Self { narrowed }
    }

    pub(crate) fn receiver_is_non_null(&self, navigation_node: Node) -> bool {
        self.narrowed.contains(&navigation_node.id())
    }
}

struct Flow<'source> {
    bytes: &'source [u8],
    /// Properties this file declares as `var` or with a getter: two reads may differ.
    unstable: HashSet<&'source str>,
    /// Functions this file declares itself, which therefore carry no stdlib contract.
    declared_functions: HashSet<&'source str>,
}

impl<'source> Flow<'source> {
    fn new(root: Node, bytes: &'source [u8]) -> Self {
        let text = |node: Node| node.utf8_text(bytes).ok();
        let mut unstable = HashSet::new();
        let mut declared_functions = HashSet::new();
        for node in crate::indexer::walk::descendants(root) {
            match node.kind() {
                KIND_FUN_DECL => declared_functions
                    .extend(node.first_child_of_kind(KIND_SIMPLE_IDENT).and_then(text)),
                KIND_PROP_DECL | KIND_CLASS_PARAM => {
                    let mutable = node
                        .first_child_of_kind(KIND_BINDING_PATTERN_KIND)
                        .and_then(text)
                        == Some("var");
                    let computed = node
                        .next_named_sibling()
                        .is_some_and(|sibling| sibling.kind() == KIND_GETTER)
                        || node.first_child_of_kind(KIND_GETTER).is_some();
                    let name = node
                        .first_child_of_kind(KIND_VAR_DECL)
                        .unwrap_or(node)
                        .first_child_of_kind(KIND_SIMPLE_IDENT);
                    if mutable || computed {
                        unstable.extend(name.and_then(text));
                    }
                }
                _ => {}
            }
        }
        Self {
            bytes,
            unstable,
            declared_functions,
        }
    }

    /// Drops what was proven about a name that `node` binds anew for its body.
    fn without_rebound(&self, node: Node, proven: Rc<Proven>) -> Rc<Proven> {
        let parameters = match node.kind() {
            KIND_FUN_DECL => node.first_child_of_kind(KIND_FUN_VALUE_PARAMS),
            KIND_LAMBDA_LIT => node.first_child_of_kind(KIND_LAMBDA_PARAMS),
            KIND_FOR_STMT => node.first_child_of_kind(KIND_VAR_DECL),
            _ => None,
        };
        let Some(parameters) = parameters.filter(|_| !proven.is_empty()) else {
            return proven;
        };
        let rebound: HashSet<&str> = crate::indexer::walk::descendants(parameters)
            .filter(|child| child.kind() == KIND_SIMPLE_IDENT)
            .filter_map(|child| child.utf8_text(self.bytes).ok())
            .collect();
        let mut visible = (*proven).clone();
        visible.retain(|path| !rebound.contains(root_of(path)));
        Rc::new(visible)
    }

    /// Queues every child of `node` with what is proven at that child.
    fn enter_children<'tree>(
        &self,
        node: Node<'tree>,
        proven: Rc<Proven>,
        pending: &mut Vec<(Node<'tree>, Rc<Proven>)>,
    ) {
        let mut cursor = node.walk();
        let children: Vec<Node> = node.named_children(&mut cursor).collect();
        match node.kind() {
            // Statements run in order: each one sees what the earlier ones proved.
            KIND_STATEMENTS => {
                let mut current = proven;
                for statement in children {
                    pending.push((statement, Rc::clone(&current)));
                    current = self.after(statement, current);
                }
            }
            KIND_IF_EXPR => {
                let condition = node.child_by_field_name("condition");
                for child in children {
                    let holds = if Some(child) == node.child_by_field_name("consequence") {
                        condition.map(|condition| self.proven_when(condition, true, 0))
                    } else if Some(child) == node.child_by_field_name("alternative") {
                        condition.map(|condition| self.proven_when(condition, false, 0))
                    } else {
                        None
                    };
                    pending.push((child, extended(&proven, holds)));
                }
            }
            kind @ (KIND_CONJUNCTION_EXPR | KIND_DISJUNCTION_EXPR) => {
                let right_runs_when = kind == KIND_CONJUNCTION_EXPR;
                if let [left, right] = children[..] {
                    let holds = self.proven_when(left, right_runs_when, 0);
                    pending.push((left, Rc::clone(&proven)));
                    pending.push((right, extended(&proven, Some(holds))));
                }
            }
            KIND_WHILE_STATEMENT => {
                let condition = children
                    .iter()
                    .find(|child| child.kind() != KIND_CONTROL_STRUCTURE_BODY);
                for child in &children {
                    let holds = condition
                        .filter(|_| child.kind() == KIND_CONTROL_STRUCTURE_BODY)
                        .map(|condition| self.proven_when(*condition, true, 0));
                    pending.push((*child, extended(&proven, holds)));
                }
            }
            _ => pending.extend(
                children
                    .into_iter()
                    .map(|child| (child, Rc::clone(&proven))),
            ),
        }
    }

    /// What is proven once `statement` has completed normally.
    fn after(&self, statement: Node, proven: Rc<Proven>) -> Rc<Proven> {
        let reassigned = self.reassigned_in(statement);
        let mut gained = self.proven_by(statement);
        gained.retain(|path| !is_overwritten(path, &reassigned));
        if reassigned.is_empty() && gained.is_empty() {
            return proven;
        }
        let mut next = (*proven).clone();
        next.retain(|path| !is_overwritten(path, &reassigned));
        next.extend(gained);
        Rc::new(next)
    }

    /// What completing `statement` proves: a guard that leaves the scope, a
    /// precondition call, `!!`, or an elvis whose fallback leaves the scope.
    fn proven_by(&self, statement: Node) -> Proven {
        match statement.kind() {
            KIND_IF_EXPR => {
                let Some(condition) = statement.child_by_field_name("condition") else {
                    return Proven::new();
                };
                let leaves = |field| {
                    statement
                        .child_by_field_name(field)
                        .is_some_and(|branch| self.leaves_scope(branch))
                };
                if leaves("consequence") {
                    self.proven_when(condition, false, 0)
                } else if leaves("alternative") {
                    self.proven_when(condition, true, 0)
                } else {
                    Proven::new()
                }
            }
            KIND_CALL_EXPR => self.proven_by_call(statement),
            KIND_POSTFIX_EXPRESSION => self.non_null(statement),
            KIND_ELVIS_EXPR => self.proven_by_elvis(statement),
            // An initializer runs before the next statement, like any expression.
            KIND_PROP_DECL => {
                let mut cursor = statement.walk();
                let initializer = statement.named_children(&mut cursor).find(|child| {
                    matches!(
                        child.kind(),
                        KIND_ELVIS_EXPR | KIND_POSTFIX_EXPRESSION | KIND_CALL_EXPR
                    )
                });
                initializer
                    .map(|expression| self.proven_by(expression))
                    .unwrap_or_default()
            }
            _ => Proven::new(),
        }
    }

    fn proven_by_call(&self, call: Node) -> Proven {
        // `require(x) { message }` wraps the call that holds the arguments.
        let call = call
            .named_child(0)
            .filter(|callee| callee.kind() == KIND_CALL_EXPR)
            .unwrap_or(call);
        let argument = call
            .first_child_of_kind(KIND_CALL_SUFFIX)
            .and_then(|suffix| suffix.first_child_of_kind(KIND_VALUE_ARGS))
            .and_then(|arguments| arguments.first_child_of_kind(KIND_VALUE_ARG))
            .and_then(|argument| {
                // A named argument's expression follows its label.
                let last = argument.named_child_count().checked_sub(1)?;
                argument.named_child(last as u32)
            });
        match (self.stdlib_callee(call), argument) {
            (Some("require" | "check"), Some(condition)) => self.proven_when(condition, true, 0),
            (Some("requireNotNull" | "checkNotNull"), Some(value)) => self.non_null(value),
            _ => Proven::new(),
        }
    }

    fn proven_by_elvis(&self, elvis: Node) -> Proven {
        let count = elvis.named_child_count() as u32;
        match (
            elvis.named_child(0),
            elvis.named_child(count.saturating_sub(1)),
        ) {
            (Some(value), Some(fallback)) if count > 1 && self.leaves_scope(fallback) => {
                self.non_null(value)
            }
            _ => Proven::new(),
        }
    }

    /// What is proven where `condition` evaluated to `outcome`.
    fn proven_when(&self, condition: Node, outcome: bool, depth: usize) -> Proven {
        if depth >= MAX_CST_DESCENT_DEPTH {
            return Proven::new();
        }
        let operand = |index| condition.named_child(index);
        let recurse = |node: Option<Node>, outcome| {
            node.map(|node| self.proven_when(node, outcome, depth + 1))
                .unwrap_or_default()
        };
        match condition.kind() {
            KIND_PARENTHESIZED_EXPR => recurse(operand(0), outcome),
            KIND_PREFIX_EXPR if condition.child(0).is_some_and(|op| op.kind() == KIND_BANG) => {
                recurse(operand(0), !outcome)
            }
            kind @ (KIND_CONJUNCTION_EXPR | KIND_DISJUNCTION_EXPR) => {
                let left = recurse(operand(0), outcome);
                let right = recurse(operand(1), outcome);
                // `a && b` being true, or `a || b` being false, fixes both sides;
                // the other two outcomes prove only what either side would.
                if (kind == KIND_CONJUNCTION_EXPR) == outcome {
                    left.union(&right).cloned().collect()
                } else {
                    left.intersection(&right).cloned().collect()
                }
            }
            KIND_EQUALITY_EXPRESSION => {
                let (Some(left), Some(operator), Some(right)) =
                    (condition.child(0), condition.child(1), condition.child(2))
                else {
                    return Proven::new();
                };
                let value = match (left.kind(), right.kind()) {
                    (_, KIND_NULL_LITERAL) => left,
                    (KIND_NULL_LITERAL, _) => right,
                    _ => return Proven::new(),
                };
                let differs = matches!(operator.kind(), KIND_NOT_EQUAL | KIND_NOT_IDENTICAL);
                if differs == outcome {
                    self.non_null(value)
                } else {
                    Proven::new()
                }
            }
            KIND_CHECK_EXPR => {
                // `!is` parses as two tokens, `!` then `is`.
                let mut cursor = condition.walk();
                let operators: Vec<&str> = condition
                    .children(&mut cursor)
                    .filter(|child| !child.is_named())
                    .map(|child| child.kind())
                    .collect();
                let negated = match operators[..] {
                    [KIND_KW_IS] => false,
                    [KIND_BANG, KIND_KW_IS] | [KIND_KW_IS_NOT] => true,
                    _ => return Proven::new(),
                };
                let checks_nullable = condition.first_child_of_kind(KIND_NULLABLE_TYPE).is_some();
                match operand(0) {
                    Some(value) if !checks_nullable && negated != outcome => self.non_null(value),
                    _ => Proven::new(),
                }
            }
            _ => Proven::new(),
        }
    }

    /// Every path that `value != null` proves: the value itself and each
    /// receiver it reaches through `?.`. A plain `.` proves nothing about its
    /// receiver, which may be a nullable one that an extension accepts.
    fn non_null(&self, value: Node) -> Proven {
        let mut proven = Proven::new();
        let mut current = Some(value);
        while let Some(node) = current {
            let Some(path) = self.path(node) else { break };
            if self.is_stable(&path) {
                proven.insert(path);
            }
            current = safe_call_receiver(node);
        }
        proven
    }

    fn is_stable(&self, path: &str) -> bool {
        path.split('.')
            .skip(1)
            .all(|member| !self.unstable.contains(member))
    }

    /// `account?.value!!` → `account.value`; `None` for calls, indexing and the like.
    fn path(&self, node: Node) -> Option<String> {
        let mut segments = Vec::new();
        let mut current = node;
        loop {
            match current.kind() {
                KIND_SIMPLE_IDENT => {
                    segments.push(current.utf8_text(self.bytes).ok()?);
                    break;
                }
                KIND_NAV_EXPR => {
                    let count = current.named_child_count() as u32;
                    let suffix = current.named_child(count.checked_sub(1)?)?;
                    if suffix.child(0)?.kind() == KIND_COLON_COLON {
                        return None;
                    }
                    let member = suffix.first_child_of_kind(KIND_SIMPLE_IDENT)?;
                    segments.push(member.utf8_text(self.bytes).ok()?);
                    current = current.named_child(0)?;
                }
                KIND_PARENTHESIZED_EXPR => current = current.named_child(0)?,
                KIND_POSTFIX_EXPRESSION if current.child(1)?.kind() == KIND_BANG_BANG => {
                    current = current.child(0)?;
                }
                _ => return None,
            }
        }
        segments.reverse();
        Some(segments.join("."))
    }

    fn stdlib_callee(&self, call: Node) -> Option<&str> {
        let callee = call.named_child(0)?;
        (callee.kind() == KIND_SIMPLE_IDENT)
            .then(|| callee.utf8_text(self.bytes).ok())
            .flatten()
            .filter(|name| !self.declared_functions.contains(name))
    }

    /// Whether control never continues past `branch`.
    fn leaves_scope(&self, branch: Node) -> bool {
        let mut current = branch;
        while matches!(
            current.kind(),
            KIND_CONTROL_STRUCTURE_BODY | KIND_STATEMENTS
        ) {
            let count = current.named_child_count() as u32;
            let Some(last) = count
                .checked_sub(1)
                .and_then(|index| current.named_child(index))
            else {
                return false;
            };
            current = last;
        }
        match current.kind() {
            KIND_JUMP_EXPR => true,
            KIND_CALL_EXPR => matches!(self.stdlib_callee(current), Some("error" | "TODO")),
            _ => false,
        }
    }

    /// The path an assignment writes: `a.b` for `a.b = x`.
    fn assigned_path(&self, target: Node) -> Option<String> {
        let mut cursor = target.walk();
        let mut segments = Vec::new();
        for child in target.named_children(&mut cursor) {
            let segment = match child.kind() {
                KIND_NAV_SUFFIX => child.first_child_of_kind(KIND_SIMPLE_IDENT)?,
                _ => child,
            };
            segments.push(self.path(segment)?);
        }
        (!segments.is_empty()).then(|| segments.join("."))
    }

    /// Paths assigned or redeclared anywhere inside `statement`.
    fn reassigned_in(&self, statement: Node) -> HashSet<String> {
        crate::indexer::walk::descendants(statement)
            .filter_map(|node| match node.kind() {
                KIND_ASSIGNMENT => self
                    .assigned_path(node.first_child_of_kind(KIND_DIRECTLY_ASSIGNABLE_EXPRESSION)?),
                KIND_VAR_DECL => self.path(node.first_child_of_kind(KIND_SIMPLE_IDENT)?),
                _ => None,
            })
            .collect()
    }
}

fn safe_call_receiver(node: Node) -> Option<Node> {
    if node.kind() != KIND_NAV_EXPR {
        return None;
    }
    let last = node.named_child_count().checked_sub(1)?;
    let suffix = node.named_child(last as u32)?;
    (suffix.child(0)?.kind() == KIND_KW_SAFE_CALL)
        .then(|| node.named_child(0))
        .flatten()
}

fn is_overwritten(path: &str, written: &HashSet<String>) -> bool {
    written.iter().any(|target| {
        path == target
            || path
                .strip_prefix(target.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

fn root_of(path: &str) -> &str {
    path.split('.').next().unwrap_or(path)
}

fn extended(proven: &Rc<Proven>, gained: Option<Proven>) -> Rc<Proven> {
    match gained {
        Some(gained) if !gained.is_empty() => {
            Rc::new(proven.iter().cloned().chain(gained).collect())
        }
        _ => Rc::clone(proven),
    }
}
