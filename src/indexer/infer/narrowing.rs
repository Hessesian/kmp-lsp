//! Flow-sensitive non-null narrowing: which member accesses have a receiver that
//! an earlier check already proved to be non-null.
//!
//! One top-down pass carries the proven paths into each region a condition
//! guards, so no node ever walks back up the tree.

use std::collections::{BTreeSet, HashSet};
use std::rc::Rc;

use tree_sitter::Node;

use crate::node_ext::NodeExt;
use crate::queries::{KIND_NAV_EXPR, KIND_SIMPLE_IDENT};
use crate::util::MAX_CST_DESCENT_DEPTH;

const KIND_STATEMENTS: &str = "statements";
const KIND_BODY: &str = "control_structure_body";
const KIND_CONJUNCTION: &str = "conjunction_expression";
const KIND_DISJUNCTION: &str = "disjunction_expression";
const KIND_ELVIS: &str = "elvis_expression";

/// Paths such as `account` or `account.value` that are known to be non-null.
type Proven = BTreeSet<String>;

/// The `navigation_expression` nodes of one tree whose receiver is proven non-null.
pub(crate) struct NullNarrowing {
    narrowed: HashSet<usize>,
}

impl NullNarrowing {
    pub(crate) fn of(root: Node, bytes: &[u8]) -> Self {
        let flow = Flow { bytes };
        let mut narrowed = HashSet::new();
        let mut pending = vec![(root, Rc::new(Proven::new()))];
        while let Some((node, proven)) = pending.pop() {
            let receiver_is_proven = node.kind() == KIND_NAV_EXPR
                && node
                    .named_child(0)
                    .and_then(|receiver| flow.path(receiver))
                    .is_some_and(|path| proven.contains(&path));
            if receiver_is_proven {
                narrowed.insert(node.id());
            }
            flow.enter_children(node, proven, &mut pending);
        }
        Self { narrowed }
    }

    pub(crate) fn receiver_is_non_null(&self, navigation_node: Node) -> bool {
        self.narrowed.contains(&navigation_node.id())
    }
}

struct Flow<'source> {
    bytes: &'source [u8],
}

impl Flow<'_> {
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
            "if_expression" => {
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
            kind @ (KIND_CONJUNCTION | KIND_DISJUNCTION) => {
                let right_runs_when = kind == KIND_CONJUNCTION;
                if let [left, right] = children[..] {
                    let holds = self.proven_when(left, right_runs_when, 0);
                    pending.push((left, Rc::clone(&proven)));
                    pending.push((right, extended(&proven, Some(holds))));
                }
            }
            "while_statement" => {
                let condition = children.iter().find(|child| child.kind() != KIND_BODY);
                for child in &children {
                    let holds = condition
                        .filter(|_| child.kind() == KIND_BODY)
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
        let gained = self.proven_by(statement);
        if reassigned.is_empty() && gained.is_empty() {
            return proven;
        }
        let mut next = (*proven).clone();
        next.retain(|path| !reassigned.contains(root_of(path)));
        next.extend(gained);
        Rc::new(next)
    }

    /// What completing `statement` proves: a guard that leaves the scope, a
    /// precondition call, `!!`, or an elvis whose fallback leaves the scope.
    fn proven_by(&self, statement: Node) -> Proven {
        match statement.kind() {
            "if_expression" => {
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
            "call_expression" => {
                let argument = statement
                    .first_child_of_kind("call_suffix")
                    .and_then(|suffix| suffix.first_child_of_kind("value_arguments"))
                    .and_then(|arguments| arguments.first_child_of_kind("value_argument"))
                    .and_then(|argument| argument.named_child(0));
                match (self.callee(statement), argument) {
                    (Some("require" | "check"), Some(condition)) => {
                        self.proven_when(condition, true, 0)
                    }
                    (Some("requireNotNull" | "checkNotNull"), Some(value)) => self.non_null(value),
                    _ => Proven::new(),
                }
            }
            "postfix_expression" => self.non_null(statement),
            KIND_ELVIS => self.proven_by_elvis(statement),
            "property_declaration" => statement
                .first_child_of_kind(KIND_ELVIS)
                .map(|elvis| self.proven_by_elvis(elvis))
                .unwrap_or_default(),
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
            "parenthesized_expression" => recurse(operand(0), outcome),
            "prefix_expression" if condition.child(0).is_some_and(|op| op.kind() == "!") => {
                recurse(operand(0), !outcome)
            }
            kind @ (KIND_CONJUNCTION | KIND_DISJUNCTION) => {
                let left = recurse(operand(0), outcome);
                let right = recurse(operand(1), outcome);
                // `a && b` being true, or `a || b` being false, fixes both sides;
                // the other two outcomes prove only what either side would.
                if (kind == KIND_CONJUNCTION) == outcome {
                    left.union(&right).cloned().collect()
                } else {
                    left.intersection(&right).cloned().collect()
                }
            }
            "equality_expression" => {
                let (Some(left), Some(operator), Some(right)) =
                    (condition.child(0), condition.child(1), condition.child(2))
                else {
                    return Proven::new();
                };
                let value = match (left.kind(), right.kind()) {
                    (_, "null_literal") => left,
                    ("null_literal", _) => right,
                    _ => return Proven::new(),
                };
                let differs = matches!(operator.kind(), "!=" | "!==");
                if differs == outcome {
                    self.non_null(value)
                } else {
                    Proven::new()
                }
            }
            "check_expression" => {
                // `!is` parses as two tokens, `!` then `is`.
                let mut cursor = condition.walk();
                let operators: Vec<&str> = condition
                    .children(&mut cursor)
                    .filter(|child| !child.is_named())
                    .map(|child| child.kind())
                    .collect();
                let negated = match operators[..] {
                    ["is"] => false,
                    ["!", "is"] | ["!is"] => true,
                    _ => return Proven::new(),
                };
                let checks_nullable = condition.first_child_of_kind("nullable_type").is_some();
                match operand(0) {
                    Some(value) if !checks_nullable && negated != outcome => self.non_null(value),
                    _ => Proven::new(),
                }
            }
            _ => Proven::new(),
        }
    }

    /// Every path that `value != null` proves: the value itself and each
    /// receiver on the way to it, so `a?.b` proves both `a` and `a.b`.
    fn non_null(&self, value: Node) -> Proven {
        let Some(path) = self.path(value) else {
            return Proven::new();
        };
        let prefixes = path
            .match_indices('.')
            .map(|(end, _)| path[..end].to_owned());
        prefixes.chain([path.clone()]).collect()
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
                    if suffix.child(0)?.kind() == "::" {
                        return None;
                    }
                    let member = suffix.first_child_of_kind(KIND_SIMPLE_IDENT)?;
                    segments.push(member.utf8_text(self.bytes).ok()?);
                    current = current.named_child(0)?;
                }
                "parenthesized_expression" => current = current.named_child(0)?,
                "postfix_expression" if current.child(1)?.kind() == "!!" => {
                    current = current.child(0)?;
                }
                _ => return None,
            }
        }
        segments.reverse();
        Some(segments.join("."))
    }

    fn callee(&self, call: Node) -> Option<&str> {
        let callee = call.named_child(0)?;
        (callee.kind() == KIND_SIMPLE_IDENT)
            .then(|| callee.utf8_text(self.bytes).ok())
            .flatten()
    }

    /// Whether control never continues past `branch`.
    fn leaves_scope(&self, branch: Node) -> bool {
        let mut current = branch;
        while matches!(current.kind(), KIND_BODY | KIND_STATEMENTS) {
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
            "jump_expression" => true,
            "call_expression" => matches!(self.callee(current), Some("error" | "TODO")),
            _ => false,
        }
    }

    /// Names assigned or redeclared anywhere inside `statement`.
    fn reassigned_in(&self, statement: Node) -> HashSet<String> {
        crate::indexer::walk::descendants(statement)
            .filter_map(|node| match node.kind() {
                "assignment" => node
                    .first_child_of_kind("directly_assignable_expression")?
                    .named_child(0),
                "variable_declaration" => node.first_child_of_kind(KIND_SIMPLE_IDENT),
                _ => None,
            })
            .filter_map(|target| self.path(target))
            .map(|path| root_of(&path).to_owned())
            .collect()
    }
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
