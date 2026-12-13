use blitz_dom::{BaseDocument, NodeId};

pub(super) fn select_all(document: &mut BaseDocument) -> bool {
    let roots = inline_roots(document);
    let (Some(&first), Some(&last)) = (roots.first(), roots.last()) else { return false };
    let end = run_len(document, last);
    document.set_text_selection(first, 0, last, end);
    true
}

pub(super) fn selected_text(document: &BaseDocument) -> String {
    join_runs(document, document.get_text_selection_ranges())
}

pub(super) fn has_text(document: &BaseDocument) -> bool {
    inline_roots(document).into_iter().any(|id| !run(document, id, 0, usize::MAX).trim().is_empty())
}

fn inline_roots(document: &BaseDocument) -> Vec<NodeId> {
    let mut roots = Vec::new();
    let mut stack = vec![document.root_element().id];
    while let Some(id) = stack.pop() {
        let Some(node) = document.get_node(id) else { continue };
        if node.element_data().is_some_and(|element| element.inline_layout_data.is_some()) {
            roots.push(id);
        }
        let children: Vec<NodeId> = match node.layout_children.borrow().as_ref() {
            Some(children) => children.iter().copied().collect(),
            None => node.children.iter().copied().collect(),
        };
        stack.extend(children.into_iter().rev());
    }
    roots
}

fn run_len(document: &BaseDocument, id: NodeId) -> usize {
    document
        .get_node(id)
        .and_then(|node| node.element_data())
        .and_then(|element| element.inline_layout_data.as_ref())
        .map_or(0, |layout| layout.text.len())
}

fn run(document: &BaseDocument, id: NodeId, start: usize, end: usize) -> String {
    let Some(layout) = document
        .get_node(id)
        .and_then(|node| node.element_data())
        .and_then(|element| element.inline_layout_data.as_ref())
    else {
        return String::new();
    };
    let end = end.min(layout.text.len());
    let Some(text) = layout.text.get(start..end) else { return String::new() };
    text.char_indices()
        .filter(|&(i, _)| !layout.is_inline_box_char(start + i))
        .map(|(_, c)| c)
        .collect()
}

fn join_runs(document: &BaseDocument, ranges: Vec<(NodeId, usize, usize)>) -> String {
    ranges
        .into_iter()
        .map(|(id, start, end)| run(document, id, start, end))
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}
