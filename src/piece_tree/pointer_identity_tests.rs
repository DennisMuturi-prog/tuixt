use super::*;

fn leaf(tree: &PieceTree) -> Rc<Node> {
    Rc::new(Node::new(
        BufferPosition { line: 0, column: 0 },
        BufferPosition { line: 0, column: 1 },
        0,
        1,
        BufferType::Original,
        Color::Black,
        Some(tree.black_leaf.clone()),
        Some(tree.black_leaf.clone()),
    ))
}

fn branch(_tree: &PieceTree, left: Rc<Node>, right: Rc<Node>) -> Rc<Node> {
    Rc::new(Node::new(
        BufferPosition::default(),
        BufferPosition::default(),
        0,
        0,
        BufferType::Original,
        Color::Black,
        Some(left),
        Some(right),
    ))
}

#[test]
fn next_reports_no_successor_for_structural_twin_right_child() {
    let tree = PieceTree::new("");
    let left = leaf(&tree);
    let right = leaf(&tree);
    let parent = branch(&tree, left, right.clone());

    // `right` is the right child of `parent` (which has no right subtree),
    // so it has no in-order successor. `left` is a structural twin of
    // `right`, which must not be mistaken for it.
    let mut path = NodePath::from_slice(&[parent.deref(), right.deref()]);

    assert!(
        !tree.next(&mut path),
        "the right child of `parent` has no in-order successor, but `next` \
         matched the structurally-equal left child on the way up"
    );
}

#[test]
fn next_ascends_to_the_real_ancestor_not_a_structural_twin() {
    let tree = PieceTree::new("");
    let left = leaf(&tree);
    let right = leaf(&tree);
    let parent = branch(&tree, left, right.clone());
    let sibling = leaf(&tree);
    let grandparent = branch(&tree, parent.clone(), sibling);

    // `right` is the right child of `parent`; `parent` is the left child of
    // `grandparent`, so the successor of `right` is `grandparent`. The
    // structurally-equal `left` must not be treated as `right`.
    let mut path = NodePath::from_slice(&[grandparent.deref(), parent.deref(), right.deref()]);

    assert!(tree.next(&mut path));
    assert!(
        std::ptr::eq(PieceTree::last(&path), grandparent.deref()),
        "successor must be `grandparent`, not the structurally-equal `parent`"
    );
}
