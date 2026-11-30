//! Where things go in `comos top`: tree rows, the layered graph and how it pans, timeline cells
//! and the height of each card. Pure geometry and formatting, nothing is drawn here.

use std::collections::{HashMap, HashSet};

use super::state::{NodeId, Phase, Tree};

/// The nodes that show when the collapsed ones hide what is under them, parents first.
pub fn visible(tree: &Tree, collapsed: &HashSet<NodeId>) -> Vec<usize> {
    let mut out = Vec::new();
    let mut stack: Vec<usize> = tree.roots.iter().rev().copied().collect();
    while let Some(at) = stack.pop() {
        out.push(at);
        if !collapsed.contains(&tree.nodes[at].id) {
            stack.extend(tree.nodes[at].children.iter().rev());
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    pub node: usize,
    /// The branch lines before the node, such as `│  └─ `.
    pub branch: String,
    /// What continues those lines on a row below the node's own.
    pub below: String,
}

/// The tree view's rows with their branch lines.
pub fn tree_rows(tree: &Tree, collapsed: &HashSet<NodeId>) -> Vec<TreeRow> {
    let last = |at: usize| match tree.nodes[at].parent {
        Some(p) => tree.nodes[p].children.last() == Some(&at),
        None => true,
    };
    visible(tree, collapsed)
        .into_iter()
        .map(|node| {
            let Some(parent) = tree.nodes[node].parent else {
                return TreeRow {
                    node,
                    branch: String::new(),
                    below: String::new(),
                };
            };
            // The lines of the ancestors that are not roots, outermost first.
            let mut up: Vec<&str> = std::iter::successors(Some(parent), |p| tree.nodes[*p].parent)
                .filter(|p| tree.nodes[*p].parent.is_some())
                .map(|p| if last(p) { "   " } else { "│  " })
                .collect();
            up.reverse();
            let up = up.concat();
            let (here, next) = if last(node) {
                ("└─ ", "   ")
            } else {
                ("├─ ", "│  ")
            };
            TreeRow {
                node,
                branch: format!("{up}{here}"),
                below: format!("{up}{next}"),
            }
        })
        .collect()
}

pub const CARD_HEIGHT: usize = 5;
/// Columns between neighbouring subtrees.
const GAP: usize = 2;
/// How far from a card's middle a handover line leaves or enters it.
const PORT: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    pub node: usize,
    pub layer: usize,
    pub x: usize,
    pub y: usize,
    pub width: usize,
}

impl Place {
    pub fn middle(&self) -> usize {
        self.x + self.width / 2
    }
}

/// A card whose task was handed over to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handed {
    pub to: usize,
    /// The old worker's node, if the tree has it.
    pub from: Option<usize>,
    pub from_name: String,
}

#[derive(Debug, Default)]
pub struct Graph {
    pub places: Vec<Place>,
    pub width: usize,
    pub height: usize,
    /// Solid "supervises" cells: column, row, glyph.
    pub solid: Vec<(usize, usize, char)>,
    /// Dotted "handed over" cells, drawn first so a solid line stays whole where they cross.
    pub dotted: Vec<(usize, usize, char)>,
    /// A handover too far apart for a line, named under its card: column, row, text, width.
    pub labels: Vec<(usize, usize, String, usize)>,
}

impl Graph {
    pub fn place(&self, node: usize) -> Option<&Place> {
        self.places.iter().find(|p| p.node == node)
    }
}

/// A top-down layered drawing of the visible tree: each parent centered over its children.
pub fn graph(
    tree: &Tree,
    collapsed: &HashSet<NodeId>,
    card_width: impl Fn(usize) -> usize,
    handed: &[Handed],
) -> Graph {
    let nodes = visible(tree, collapsed);
    let shown: HashSet<usize> = nodes.iter().copied().collect();
    let children = |n: usize| -> &[usize] {
        if collapsed.contains(&tree.nodes[n].id) {
            &[]
        } else {
            &tree.nodes[n].children
        }
    };
    // Subtree widths, children before parents.
    let mut spans: HashMap<usize, usize> = HashMap::new();
    for &n in nodes.iter().rev() {
        let below: usize = children(n).iter().map(|c| spans[c]).sum();
        let below = below + GAP * children(n).len().saturating_sub(1);
        spans.insert(n, below.max(card_width(n)));
    }
    let mut lefts: HashMap<usize, (usize, usize)> = HashMap::new();
    let mut x = 0;
    for &root in &tree.roots {
        lefts.insert(root, (x, 0));
        x += spans[&root] + GAP;
    }
    let width = x.saturating_sub(GAP);
    for &n in &nodes {
        let (left, layer) = lefts[&n];
        let kids = children(n);
        let total: usize =
            kids.iter().map(|c| spans[c]).sum::<usize>() + GAP * kids.len().saturating_sub(1);
        let mut x = left + spans[&n].saturating_sub(total) / 2;
        for &c in kids {
            lefts.insert(c, (x, layer + 1));
            x += spans[&c] + GAP;
        }
    }
    // Columns, parents after their children so they can sit over them.
    let mut columns: HashMap<usize, usize> = HashMap::new();
    for &n in nodes.iter().rev() {
        let (left, _) = lefts[&n];
        let own = card_width(n);
        let middle = |c: &usize| columns[c] + card_width(*c) / 2;
        let x = match (children(n).first(), children(n).last()) {
            (Some(a), Some(b)) => ((middle(a) + middle(b)) / 2).saturating_sub(own / 2),
            _ => left + (spans[&n] - own) / 2,
        };
        columns.insert(n, x.clamp(left, left + spans[&n] - own));
    }

    let layer = |n: usize| lefts[&n].1;
    let layers = nodes.iter().map(|n| layer(*n) + 1).max().unwrap_or(0);
    let handed: Vec<&Handed> = handed.iter().filter(|h| shown.contains(&h.to)).collect();
    // Under a layer's cards: two rows for handovers if it has any, two for the lines to the
    // children if it has any.
    let lane: Vec<usize> = (0..layers)
        .map(|l| 2 * usize::from(handed.iter().any(|h| layer(h.to) == l)))
        .collect();
    let bus: Vec<usize> = (0..layers)
        .map(|l| {
            let parents = nodes
                .iter()
                .any(|n| layer(*n) == l && !children(*n).is_empty());
            2 * usize::from(parents)
        })
        .collect();
    let mut rows = vec![0; layers];
    let mut y = 0;
    for l in 0..layers {
        rows[l] = y;
        y += CARD_HEIGHT + lane[l] + bus[l];
    }

    let mut out = Graph {
        places: nodes
            .iter()
            .map(|&n| Place {
                node: n,
                layer: layer(n),
                x: columns[&n],
                y: rows[layer(n)],
                width: card_width(n),
            })
            .collect(),
        width,
        height: y,
        ..Graph::default()
    };
    let places: HashMap<usize, Place> = out.places.iter().map(|p| (p.node, *p)).collect();
    for p in &out.places {
        let kids: Vec<usize> = children(p.node)
            .iter()
            .map(|c| places[c].middle())
            .collect();
        let (Some(&first), Some(&last)) = (kids.first(), kids.last()) else {
            continue;
        };
        let under = p.y + CARD_HEIGHT;
        let row = under + lane[p.layer];
        let from = p.middle();
        for y in under..row {
            out.solid.push((from, y, '│'));
        }
        for x in first.min(from)..=last.max(from) {
            let up = x == from;
            let down = kids.contains(&x);
            let left = x > first.min(from);
            let right = x < last.max(from);
            out.solid.push((x, row, junction(up, down, left, right)));
        }
        for x in kids {
            out.solid.push((x, row + 1, '▼'));
        }
    }
    for h in handed {
        let to = places[&h.to];
        let under = to.y + CARD_HEIGHT;
        let source = h
            .from
            .and_then(|f| places.get(&f))
            .filter(|f| f.layer == to.layer && f.node != to.node);
        let Some(from) = source else {
            let text = format!("┊ from {}", h.from_name);
            out.labels.push((to.x + 1, under + 1, text, to.width - 1));
            continue;
        };
        let rightward = from.middle() < to.middle();
        let (start, end) = if rightward {
            (from.middle() + PORT, to.middle() - PORT)
        } else {
            (from.middle() - PORT, to.middle() + PORT)
        };
        out.dotted.push((start, under, '┊'));
        out.dotted.push((end, under, '▲'));
        let (a, b) = (start.min(end), start.max(end));
        out.dotted.push((a, under + 1, '╰'));
        out.dotted.extend((a + 1..b).map(|x| (x, under + 1, '┈')));
        out.dotted.push((b, under + 1, '╯'));
    }
    out
}

/// The box drawing glyph that joins these sides.
fn junction(up: bool, down: bool, left: bool, right: bool) -> char {
    match (up, down, left, right) {
        (true, true, true, true) => '┼',
        (true, true, true, false) => '┤',
        (true, true, false, true) => '├',
        (true, false, true, true) => '┴',
        (false, true, true, true) => '┬',
        (true, false, true, false) => '╯',
        (true, false, false, true) => '╰',
        (false, true, true, false) => '╮',
        (false, true, false, true) => '╭',
        (_, _, false, false) => '│',
        (false, false, _, _) => '─',
    }
}

/// How far to scroll `total` cells in a window of `window`, so that the `length` cells at
/// `start` are in view, in the middle where that is possible.
pub fn pan(start: usize, length: usize, total: usize, window: usize) -> usize {
    (start + length / 2)
        .saturating_sub(window / 2)
        .min(total.saturating_sub(window))
}

/// The `width` cells of the time from `from` to `to`. A cell that covers several phases shows
/// the first of waiting, busy and idle among them, so a short wait is never lost.
pub fn timeline(segments: &[(i64, Phase)], from: i64, to: i64, width: usize) -> Vec<Phase> {
    let span = i128::from((to - from).max(1));
    (0..width)
        .map(|i| {
            let edge = |i: usize| from + (span * i as i128 / width as i128) as i64;
            let (start, end) = (edge(i), edge(i + 1).max(edge(i) + 1));
            segments
                .iter()
                .enumerate()
                .filter(|(k, (since, _))| {
                    let until = segments.get(k + 1).map_or(to, |next| next.0);
                    *since < end && until > start
                })
                .map(|(_, (_, phase))| *phase)
                .max()
                .unwrap_or(Phase::Gone)
        })
        .collect()
}

/// One block per value, as tall as its share of the largest.
pub fn sparkline(values: impl IntoIterator<Item = u64>) -> String {
    const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let values: Vec<u64> = values.into_iter().collect();
    let top = values.iter().copied().max().unwrap_or(0).max(1);
    values
        .iter()
        .map(|v| BLOCKS[(u128::from(*v) * 7 / u128::from(top)) as usize])
        .collect()
}

/// A token count in a few columns: `950`, `45.2k`, `1.3M`.
pub fn tokens(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..999_950 => format!("{:.1}k", n as f64 / 1000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

/// A duration in a few columns: `42s`, `3m12s`, `1h04m`.
pub fn age(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// A duration to the minute, for one that is only background: `42s`, `56m`, `1h04m`.
pub fn rough_age(ms: i64) -> String {
    match ms.max(0) / 1000 {
        s @ 60..3600 => format!("{}m", s / 60),
        _ => age(ms),
    }
}

/// Rows of a focused worker's card: four lines and the border.
pub const FOCUS_CARD_HEIGHT: usize = 6;
/// The narrowest a focused card gets before it takes a row of its own.
const FOCUS_CARD_MIN: usize = 50;
const FOCUS_GAP: usize = 2;

/// The columns a focused card steps in for each worker above it.
const FOCUS_INDENT: usize = 3;
/// The narrowest the indent may leave a card.
const FOCUS_NESTED_MIN: usize = 24;

/// How many focused cards go side by side in `inner` columns.
pub fn focus_per_row(inner: usize) -> usize {
    if inner >= 2 * FOCUS_CARD_MIN + FOCUS_GAP {
        2
    } else {
        1
    }
}

/// The row and the place in it of each focused card, given their depths, depth first (0 is a
/// direct worker of the supervisor). Only direct workers with none of their own share a row.
pub fn focus_slots(depths: &[usize], per_row: usize) -> Vec<(usize, usize)> {
    let mut slots: Vec<(usize, usize)> = Vec::with_capacity(depths.len());
    let mut shared_before = false;
    for (i, depth) in depths.iter().enumerate() {
        let shares = *depth == 0 && depths.get(i + 1).is_none_or(|next| next <= depth);
        let slot = match slots.last() {
            Some(&(row, place)) if shares && shared_before && place + 1 < per_row => {
                (row, place + 1)
            }
            Some(&(row, _)) => (row + 1, 0),
            None => (0, 0),
        };
        slots.push(slot);
        shared_before = shares;
    }
    slots
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusCell {
    pub row: usize,
    /// Where the card starts and how wide it is.
    pub x: usize,
    pub width: usize,
    /// The branch lines left of the card's first row, and of the rows below it.
    pub branch: String,
    pub below: String,
    /// Whether the indent has a step for every worker above this one. Where it is too narrow
    /// for that, the outermost steps are left out.
    pub whole: bool,
}

/// Where each focused card goes in `inner` columns, given their depths as in [`focus_slots`].
pub fn focus_cells(depths: &[usize], inner: usize) -> Vec<FocusCell> {
    let per_row = focus_per_row(inner);
    let half = inner.saturating_sub(FOCUS_GAP * (per_row - 1)) / per_row;
    let most = inner.saturating_sub(FOCUS_NESTED_MIN) / FOCUS_INDENT;
    let slots = focus_slots(depths, per_row);
    // Whether a card after `i` is a later sibling of the one at `level` on the way to `i`.
    let more = |i: usize, level: usize| {
        let after = depths[i + 1..].iter().find(|d| **d <= level);
        after == Some(&level)
    };
    (0..depths.len())
        .map(|i| {
            let depth = depths[i];
            let (row, place) = slots[i];
            let levels = depth.min(most);
            let (mut branch, mut below) = (String::new(), String::new());
            for level in depth - levels + 1..=depth {
                let (here, next) = match (level == depth, more(i, level)) {
                    (true, true) => ("├─ ", "│  "),
                    (true, false) => ("└─ ", "   "),
                    (false, true) => ("│  ", "│  "),
                    (false, false) => ("   ", "   "),
                };
                branch.push_str(here);
                below.push_str(next);
            }
            // A direct worker with workers of its own has the whole row.
            let alone = depth > 0 || depths.get(i + 1).is_some_and(|next| *next > depth);
            let (x, width) = if alone {
                (levels * FOCUS_INDENT, inner - levels * FOCUS_INDENT)
            } else {
                (place * (half + FOCUS_GAP), half)
            };
            FocusCell {
                row,
                x,
                width,
                branch,
                below,
                whole: levels == depth,
            }
        })
        .collect()
}

/// The card a row below or above `at`, at the same place in it; a shorter row is reached at
/// its last card.
pub fn focus_step(slots: &[(usize, usize)], at: usize, down: bool) -> usize {
    let Some(&(row, place)) = slots.get(at) else {
        return at;
    };
    let wanted = if down {
        Some(row + 1)
    } else {
        row.checked_sub(1)
    };
    slots
        .iter()
        .enumerate()
        .filter(|(_, slot)| Some(slot.0) == wanted && slot.1 <= place)
        .map(|(i, _)| i)
        .next_back()
        .unwrap_or(at)
}

pub const HEADER_HEIGHT: u16 = 3;
pub const APPROVAL_HEIGHT: u16 = 3;
/// The rows the main card keeps, if it needs them, before the detail card gets what it asks for.
const MAIN_MIN: u16 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heights {
    pub header: u16,
    pub main: u16,
    pub approval: u16,
    pub detail: u16,
    pub footer: u16,
}

/// Share `total` rows. The last line, the header and an open approval come first. The detail
/// card takes what the main card, which wants `main` rows, leaves, or a third when that is
/// more; it is left out when not even a card of one line fits. The main card gets all that is
/// left over.
pub fn heights(total: u16, main: u16, approval: bool, detail: u16) -> Heights {
    let footer = 1.min(total);
    let mut rest = total - footer;
    let mut take = |want: u16| {
        let got = want.min(rest);
        rest -= got;
        got
    };
    let header = take(HEADER_HEIGHT);
    let approval = take(if approval { APPROVAL_HEIGHT } else { 0 });
    let floor = main.min(MAIN_MIN);
    let detail = if rest >= floor + 3 {
        let spare = rest.saturating_sub(main).max(rest / 3).max(3);
        detail.min(spare).min(rest - floor)
    } else {
        0
    };
    Heights {
        header,
        main: rest - detail,
        approval,
        detail,
        footer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::state::tests::{family, worker};

    fn names(tree: &Tree, rows: &[usize]) -> Vec<String> {
        rows.iter()
            .map(|n| tree.nodes[*n].id.name().to_owned())
            .collect()
    }

    #[test]
    fn tree_rows_draw_branches_and_skip_what_is_folded() {
        let tree = Tree::build(&family());
        let drawn = |collapsed: &HashSet<NodeId>| -> Vec<String> {
            tree_rows(&tree, collapsed)
                .iter()
                .map(|r| format!("{}{}", r.branch, tree.nodes[r.node].id.name()))
                .collect()
        };
        assert_eq!(
            drawn(&HashSet::new()),
            [
                "human",
                "└─ claude.p.w1",
                "   ├─ codex.p.w1",
                "   └─ pi.p.w1",
                "      └─ agy.p.w1",
                "claude.p.1",
                "└─ opencode.p.w1",
            ]
        );
        let folded = HashSet::from([NodeId::Worker("claude.p.w1".into())]);
        assert_eq!(
            names(&tree, &visible(&tree, &folded)),
            ["human", "claude.p.w1", "claude.p.1", "opencode.p.w1"]
        );
    }

    #[test]
    fn the_graph_layers_by_depth_without_overlap_and_centers_parents() {
        let tree = Tree::build(&family());
        let g = graph(&tree, &HashSet::new(), |_| 20, &[]);
        let at = |name: &str| {
            let n = tree.find(&NodeId::Worker(name.into())).expect("node");
            *g.place(n).expect("placed")
        };
        let (lead, codex, pi, agy) = (
            at("claude.p.w1"),
            at("codex.p.w1"),
            at("pi.p.w1"),
            at("agy.p.w1"),
        );
        assert_eq!([lead.layer, codex.layer, pi.layer, agy.layer], [1, 2, 2, 3]);
        assert_eq!([lead.y, codex.y, agy.y], [7, 14, 21]);
        assert_eq!((codex.x, pi.x), (0, 22));
        assert_eq!(lead.middle(), (codex.middle() + pi.middle()) / 2);
        assert_eq!(agy.middle(), pi.middle());
        assert_eq!(g.width, 42 + 2 + 20);
        assert_eq!(g.height, 26);
        for a in &g.places {
            for b in &g.places {
                let apart = a.node == b.node
                    || a.layer != b.layer
                    || a.x + a.width <= b.x
                    || b.x + b.width <= a.x;
                assert!(apart, "{a:?} overlaps {b:?}");
            }
        }
        // From the lead down to its two children.
        let row = lead.y + CARD_HEIGHT;
        let glyph = |x: usize, y: usize| {
            g.solid
                .iter()
                .find(|(a, b, _)| (*a, *b) == (x, y))
                .map(|c| c.2)
        };
        assert_eq!(glyph(codex.middle(), row), Some('╭'));
        assert_eq!(glyph(lead.middle(), row), Some('┴'));
        assert_eq!(glyph(pi.middle(), row), Some('╮'));
        assert_eq!(glyph(codex.middle(), row + 1), Some('▼'));
        assert_eq!(glyph(agy.middle(), pi.y + CARD_HEIGHT), Some('│'));
    }

    #[test]
    fn a_handover_between_siblings_is_a_dotted_line_and_a_far_one_a_label() {
        let rows = [
            worker("a", "human", 0),
            worker("b", "human", 1),
            worker("c", "b", 2),
        ];
        let tree = Tree::build(&rows);
        let node = |name: &str| tree.find(&NodeId::Worker(name.into())).expect("node");
        let handed = [
            Handed {
                to: node("b"),
                from: Some(node("a")),
                from_name: "a".into(),
            },
            Handed {
                to: node("c"),
                from: Some(node("a")),
                from_name: "a".into(),
            },
        ];
        let g = graph(&tree, &HashSet::new(), |_| 20, &handed);
        let (a, b) = (
            *g.place(node("a")).expect("a"),
            *g.place(node("b")).expect("b"),
        );
        let under = a.y + CARD_HEIGHT;
        assert!(g.dotted.contains(&(a.middle() + PORT, under, '┊')));
        assert!(g.dotted.contains(&(b.middle() - PORT, under, '▲')));
        assert!(g.dotted.contains(&(a.middle() + PORT, under + 1, '╰')));
        assert!(g.dotted.contains(&(b.middle() - PORT, under + 1, '╯')));
        // c is a layer below a, so it names the old worker instead.
        assert_eq!(g.labels.len(), 1);
        assert_eq!(g.labels[0].2, "┊ from a");
        // The supervision line passes the handover rows on its way down.
        assert!(g.solid.contains(&(b.middle(), under, '│')));
    }

    #[test]
    fn focused_cards_pair_up_only_when_there_is_room() {
        // The screens' insides: the main card takes two columns of border and two of margin.
        let at = |screen: usize| {
            let cells = focus_cells(&[0, 0, 0], screen - 4);
            cells
                .iter()
                .map(|c| (c.row, c.x, c.width))
                .collect::<Vec<_>>()
        };
        assert_eq!(at(80), [(0, 0, 76), (1, 0, 76), (2, 0, 76)]);
        assert_eq!(at(120), [(0, 0, 57), (0, 59, 57), (1, 0, 57)]);
        assert_eq!(at(160), [(0, 0, 77), (0, 79, 77), (1, 0, 77)]);
        assert_eq!((focus_per_row(101), focus_per_row(102)), (1, 2));
        assert_eq!(focus_cells(&[0], 0)[0].width, 0);
    }

    #[test]
    fn nested_focus_cards_take_a_row_each_under_their_parent() {
        // a, a > b, a > b > c, a > d, then e and f with no workers, then g > h.
        let depths = [0, 1, 2, 1, 0, 0, 0, 1];
        let cells = focus_cells(&depths, 116);
        let placed: Vec<_> = cells
            .iter()
            .map(|c| (c.row, c.x, c.width, c.branch.as_str(), c.below.as_str()))
            .collect();
        assert_eq!(
            placed,
            [
                (0, 0, 116, "", ""),
                (1, 3, 113, "├─ ", "│  "),
                (2, 6, 110, "│  └─ ", "│     "),
                (3, 3, 113, "└─ ", "   "),
                (4, 0, 57, "", ""),
                (4, 59, 57, "", ""),
                (5, 0, 116, "", ""),
                (6, 3, 113, "└─ ", "   "),
            ]
        );
        assert!(cells.iter().all(|c| c.whole));
        // Too narrow for every step: the outermost go first, and the card says so.
        let narrow = focus_cells(&[0, 1, 2], 27);
        assert_eq!((narrow[2].x, narrow[2].branch.as_str()), (3, "└─ "));
        assert_eq!(
            narrow.iter().map(|c| c.whole).collect::<Vec<_>>(),
            [true, true, false]
        );
    }

    #[test]
    fn up_and_down_move_a_row_of_the_focused_cards() {
        let grid = focus_slots(&[0; 5], 2);
        let down: Vec<usize> = (0..5).map(|i| focus_step(&grid, i, true)).collect();
        assert_eq!(down, [2, 3, 4, 4, 4]);
        let up: Vec<usize> = (0..5).map(|i| focus_step(&grid, i, false)).collect();
        assert_eq!(up, [0, 1, 0, 1, 2]);
        // A pair, then a worker with its own.
        let mixed = focus_slots(&[0, 0, 0, 1], 2);
        assert_eq!(mixed, [(0, 0), (0, 1), (1, 0), (2, 0)]);
        let down: Vec<usize> = (0..4).map(|i| focus_step(&mixed, i, true)).collect();
        assert_eq!(down, [2, 2, 3, 3]);
        assert_eq!(focus_step(&mixed, 2, false), 0);
        assert_eq!(focus_step(&focus_slots(&[0, 0, 0], 1), 1, true), 2);
        assert_eq!(focus_step(&focus_slots(&[0], 0), 0, true), 0);
    }

    #[test]
    fn the_view_pans_with_the_selection() {
        assert_eq!(pan(50, 20, 70, 80), 0, "all fits");
        assert_eq!(pan(0, 20, 200, 80), 0);
        assert_eq!(pan(90, 20, 200, 80), 60);
        assert_eq!(pan(180, 20, 200, 80), 120);
    }

    #[test]
    fn timeline_cells_keep_short_waits_and_are_blank_outside_the_life() {
        use Phase::*;
        let segments = [
            (20, Idle),
            (40, Busy),
            (55, Waiting),
            (56, Busy),
            (80, Gone),
        ];
        assert_eq!(
            timeline(&segments, 0, 100, 10),
            [
                Gone, Gone, Idle, Idle, Busy, Waiting, Busy, Busy, Gone, Gone
            ]
        );
        // A change before the window holds at its start.
        assert_eq!(timeline(&[(-50, Busy)], 0, 100, 4), [Busy; 4]);
        assert_eq!(timeline(&[], 0, 100, 3), [Gone; 3]);
        // More cells than milliseconds.
        assert_eq!(timeline(&[(0, Idle)], 0, 2, 4), [Idle; 4]);
    }

    #[test]
    fn numbers_stay_short() {
        assert_eq!(
            [0, 999, 1000, 45_230, 999_949, 999_950, 12_300_000].map(tokens),
            ["0", "999", "1.0k", "45.2k", "999.9k", "1.0M", "12.3M"]
        );
        assert_eq!(
            [42_000, 192_000, 3_840_000].map(age),
            ["42s", "3m12s", "1h04m"]
        );
        assert_eq!(
            [42_000, 192_000, 3_381_000, 3_840_000].map(rough_age),
            ["42s", "3m", "56m", "1h04m"]
        );
        assert_eq!(sparkline([0, 50, 100]), "▁▄█");
        assert_eq!(sparkline([0, 0]), "▁▁");
        assert_eq!(sparkline([]), "");
    }

    #[test]
    fn rows_go_to_the_cards_that_matter_first() {
        let h = heights(40, 20, true, 10);
        assert_eq!(
            (h.header, h.main, h.approval, h.detail, h.footer),
            (3, 23, 3, 10, 1)
        );
        // A main card that wants it all leaves the detail card a third.
        let h = heights(25, 20, true, 10);
        assert_eq!((h.main, h.detail), (12, 6));
        // One that wants a little more than the spare rows is shown whole.
        let h = heights(27, 12, true, 10);
        assert_eq!((h.main, h.detail), (12, 8));
        // The floor holds when there is little room.
        let h = heights(16, 20, true, 10);
        assert_eq!((h.main, h.detail), (6, 3));
        // A short main card leaves the detail card its rows.
        let h = heights(22, 5, true, 10);
        assert_eq!((h.main, h.detail), (5, 10));
        let h = heights(12, 20, true, 10);
        assert_eq!((h.main, h.approval, h.detail), (5, 3, 0));
        assert_eq!(heights(0, 20, true, 10).footer, 0);
    }
}
