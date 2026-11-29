//! The tree owns boxes only: it hands a rectangle to each node along an axis
//! and the leaf draws inside it.
//!
//! Invariants:
//!
//! 1. measuring takes `avail`, because how many rows content needs depends on
//!    the width offered. Nothing may derive a row count from a content length.
//! 2. `Measure::rows <= avail.1`: a leaf clamps itself to the rows offered, so
//!    what the tree advances is always what the leaf paints.
//! 3. line breaks belong to the terminal, and only the input row has them: a
//!    frame starts with autowrap on, every other single row element clips to
//!    its box. Nothing may cut input text at a column, since a cut splits
//!    hyperlinks, wide chars and combining sequences.
//! 4. what is anchored to the far end only goes there when something between it
//!    and the start expands to fill. Otherwise it flows right after the rest,
//!    so the prompt area never grows a gap in the middle.

use std::cmp;
use std::ops::{ Index, IndexMut };
use std::ops::Range;
use smallvec::SmallVec;
use crate::util::arena::{ Arena, Id };

#[derive(Debug)]
pub struct Tree {
    nodes: Arena<Node>,
    freelist: Vec<Id<Node>>,
    root: Id<Node>
}

#[derive(Debug)]
pub struct Node {
    style: Style,
    children: SmallVec<[Id<Node>; 3]>
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Style {
    pub axis: Axis,
    pub justify: Justify,
    pub overflow: bool,
    pub hidden: bool,
    /// anchored without reserving space of its own
    pub overlay: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    #[default]
    Horizontal,
    Vertical
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Justify {
    #[default]
    Start,
    Stretch,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Point {
    pub x: u16,
    pub y: u16
}

impl Style {
    pub fn axis(mut self, axis: Axis) -> Self {
        self.axis = axis;
        self
    }

    pub fn justify(mut self, justify: Justify) -> Self {
        self.justify = justify;
        self
    }

    pub fn overflow(mut self, overflow: bool) -> Self {
        self.overflow = overflow;
        self
    }

    pub fn hidden(mut self, hidden: bool) -> Self {
        self.hidden = hidden;
        self
    }

    pub fn overlay(mut self, overlay: bool) -> Self {
        self.overlay = overlay;
        self
    }
}

/// What a leaf needs, measured against the box it was offered. Along the parent
/// axis an element occupies `cols` *or* `rows`, never both, so only one of them
/// is ever read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Measure {
    pub cols: u16,
    pub rows: u16,
    /// cursor position as an offset from the origin of the box
    pub cursor: Option<Point>,
}

impl Measure {
    pub fn line(cols: usize, cursor: Option<usize>) -> Measure {
        Measure {
            cols: cols.try_into().unwrap_or(u16::MAX),
            rows: 1,
            cursor: cursor.map(|x| Point {
                x: x.try_into().unwrap_or(u16::MAX),
                y: 0
            })
        }
    }

    pub fn rows(rows: usize) -> Measure {
        Measure {
            rows: rows.try_into().unwrap_or(u16::MAX),
            ..Measure::default()
        }
    }

    pub fn flowed(rows: u16, cursor: Option<Point>) -> Measure {
        Measure { rows, cursor, ..Measure::default() }
    }
}

pub trait Space {
    fn measure(&self, leaf: Id<Node>, avail: (u16, u16)) -> Option<Measure>;
}

impl Default for Tree {
    fn default() -> Self {
        let mut nodes = Arena::default();
        let root = nodes.alloc(Node {
            style: Style {
                axis: Axis::Vertical,
                ..Default::default()
            },
            children: Default::default()
        });
        Tree {
            nodes, root,
            freelist: Default::default()
        }
    }
}

impl Index<Id<Node>> for Tree {
    type Output = Style;
    
    fn index(&self, index: Id<Node>) -> &Self::Output {
        &self.nodes[index].style
    }
}

impl IndexMut<Id<Node>> for Tree {
    fn index_mut(&mut self, index: Id<Node>) -> &mut Self::Output {
        &mut self.nodes[index].style
    }
}

impl Tree {
    pub fn root(&self) -> Id<Node> {
        self.root
    }
    
    pub fn new_node(&mut self, parent: Id<Node>, style: Style) -> Id<Node> {
        let id = if let Some(id) = self.freelist.pop() {
            self.nodes[id].style = style;
            self.nodes[id].children.clear();
            id
        } else {
            self.nodes.alloc(Node {
                style, children: Default::default()
            })
        };
        self.nodes[parent].children.push(id);
        id
    }

    pub fn layout(
        &self,
        space: &dyn Space,
        size: (u16, u16),
        cursor: &mut Option<Point>,
        output: &mut Vec<(Id<Node>, Layout)>
    ) {
        let (columns, rows) = size;
        let root = &self.nodes[self.root];

        let state = State {
            space,
            max_size: (columns, rows),
            parent_axis: Axis::Vertical,
            range: Point { x: 0, y: 0 }..Point { x: columns, y: rows },
        };

        assert!(matches!(root.style.axis, Axis::Vertical));

        layout(self, state, self.root, cursor, output);
    }
}

#[derive(Clone, Debug)]
pub struct Layout {
    pub range: Range<Point>,
    pub size: (u16, u16),
    pub padding: u16
}

#[derive(Clone)]
struct State<'s> {
    space: &'s dyn Space,
    max_size: (u16, u16),
    parent_axis: Axis,
    range: Range<Point>,
}

impl<'s> State<'s> {
    fn with(mut self, axis: Axis, child_justify: Justify) -> State<'s> {
        self.parent_axis = axis;

        if matches!(axis, Axis::Vertical)
            && matches!(child_justify, Justify::End)
        {
            self.range.start.y = self.range.end.y - 1;
        }
        
        self
    }
}

fn layout(
    tree: &Tree,
    state: State<'_>,
    node: Id<Node>,
    cursor: &mut Option<Point>,
    output: &mut Vec<(Id<Node>, Layout)>,
)
    -> Layout
{
    if tree.nodes[node].children.is_empty() {
        layout_leaf(tree, state, node, cursor, output)
    } else {
        layout_node(tree, state, node, cursor, output)
    }
}

fn layout_node(
    tree: &Tree,
    mut state: State<'_>,
    node_id: Id<Node>,
    cursor: &mut Option<Point>,
    output: &mut Vec<(Id<Node>, Layout)>
)
    -> Layout
{
    let node = &tree.nodes[node_id];
    let mut start = 0;
    let mut end = node.children.len();

    debug_assert!(node.children.iter()
        .copied()
        .filter(|&id| !tree.nodes[id].style.hidden)
        .map(|id| tree.nodes[id].style.justify)
        .is_sorted(),
        "{:?}",
        node.children.iter()
            .copied()
            .filter(|&id| !tree.nodes[id].style.hidden)
            .map(|id| tree.nodes[id].style.justify)
            .collect::<Vec<_>>()
    );

    let mut node_layout = Layout {
        range: state.range.clone(),
        size: (0, 0),
        padding: 0
    };

    while start < end {
        let child_id = node.children[start];
        let child = &tree.nodes[child_id];

        if child.style.hidden {
            start += 1;
            continue
        }        

        if matches!(child.style.justify, Justify::Start) {
            start += 1;
        } else {
            break
        }

        assert!(!child.style.overflow);

        let child_layout = layout(
            tree,
            state.clone()
                .with(node.style.axis, child.style.justify),
            child_id,
            cursor,
            output,
        );
        match node.style.axis {
            Axis::Horizontal => {
                state.range.start.x += child_layout.size.0;
                node_layout.size.0 += child_layout.size.0;
                node_layout.size.1 = cmp::max(node_layout.size.1, child_layout.size.1);
            },
            Axis::Vertical => {
                state.range.start.y += child_layout.size.1;
                node_layout.size.0 = cmp::max(node_layout.size.0, child_layout.size.0);
                node_layout.size.1 += child_layout.size.1;
            },
        }
    }

    // a hidden sibling occupies nothing, so it cannot push anything to the far end
    let expands = node.children[start..end].iter()
        .any(|&id| !tree.nodes[id].style.hidden);
    let mut flow = Vec::new();

    while start < end {
        let child_id = node.children[end - 1];
        let child = &tree.nodes[child_id];

        if child.style.hidden {
            end -= 1;
            continue
        }        

        if matches!(child.style.justify, Justify::End) {
            end -= 1;
        } else {
            break
        }

        if !expands && !child.children.is_empty() {
            flow.push(child_id);
            continue
        }

        assert!(!child.style.overflow);

        let child_layout = layout(
            tree,
            state.clone()
                .with(node.style.axis, child.style.justify),
            child_id,
            cursor,
            output,
        );
        match node.style.axis {
            Axis::Horizontal => {
                if !child.style.overlay {
                    state.range.end.x -= child_layout.size.0;
                }
                node_layout.size.0 = state.max_size.0;
                node_layout.size.1 = cmp::max(node_layout.size.1, child_layout.size.1);
            }
            Axis::Vertical => {
                if !child.style.overlay {
                    state.range.end.y -= child_layout.size.1;
                }
                node_layout.size.0 = cmp::max(node_layout.size.0, child_layout.size.0);
                node_layout.size.1 = state.max_size.1;
            }
        }
    }

    for child_id in flow.into_iter().rev() {
        let child_layout = layout(
            tree,
            state.clone()
                .with(node.style.axis, Justify::Start),
            child_id,
            cursor,
            output,
        );
        match node.style.axis {
            Axis::Horizontal => {
                state.range.start.x += child_layout.size.0;
                node_layout.size.0 += child_layout.size.0;
                node_layout.size.1 = cmp::max(node_layout.size.1, child_layout.size.1);
            },
            Axis::Vertical => {
                state.range.start.y += child_layout.size.1;
                node_layout.size.0 = cmp::max(node_layout.size.0, child_layout.size.0);
                node_layout.size.1 += child_layout.size.1;
            },
        }
    }

    let dynamic_nodes = &node.children[start..end];

    if let Some((child_id, child)) = dynamic_nodes.first()
        .map(|&id| (id, &tree.nodes[id]))
        .filter(|_| dynamic_nodes.len() == 1)
        .filter(|(_, node)| matches!(node.style.axis, Axis::Horizontal))
        .filter(|(_, node)| matches!(node.style.justify, Justify::Stretch))
        .filter(|(_, node)| node.style.overflow && !node.style.hidden)
    {
        let child_layout = layout(
            tree,
            state.clone()
                .with(node.style.axis, child.style.justify),
            child_id,
            cursor,
            output,
        );
        node_layout.size.0 = state.max_size.0;
        node_layout.size.1 = cmp::max(node_layout.size.1, child_layout.size.1);
    } else if !dynamic_nodes.is_empty() {
        let (step, half) = {
            let total = match node.style.axis {
                Axis::Horizontal => usize::from(state.range.end.x - state.range.start.x),
                Axis::Vertical => usize::from(state.range.end.y - state.range.start.y)
            };

            let step: u16 = total.div_ceil(dynamic_nodes.len()).try_into().unwrap();
            let half = step.div_ceil(2);
            (step, half)
        };

        let prev_end = state.range.end;

        for &child_id in dynamic_nodes {
            let child = &tree.nodes[child_id];

            if child.style.hidden {
                continue
            }

            assert_eq!(child.style.justify, Justify::Stretch);
            if child.style.overflow {
                assert_ne!(child.style.axis, Axis::Horizontal);
            }

            let rem = match node.style.axis {
                Axis::Horizontal => prev_end.x - state.range.start.x,
                Axis::Vertical => prev_end.y - state.range.start.y,
            };
            let step = match rem.checked_sub(step) {
                Some(rem) if rem > half => step,
                Some(_) => rem,
                None => rem
            };

            match node.style.axis {
                Axis::Horizontal => state.range.end.x = state.range.start.x + step,
                Axis::Vertical => state.range.end.y = state.range.start.y + step
            }

            let child_layout = layout(
                tree,
                state.clone()
                    .with(node.style.axis, child.style.justify),
                child_id,
                cursor,
                output,
            );

            match node.style.axis {
                Axis::Horizontal => {
                    state.range.start.x += child_layout.size.0;
                    node_layout.size.0 += child_layout.size.0;
                    node_layout.size.1 = cmp::max(node_layout.size.1, child_layout.size.1);
                },
                Axis::Vertical => {
                    state.range.start.y += child_layout.size.1;
                    node_layout.size.0 = cmp::max(node_layout.size.0, child_layout.size.0);
                    node_layout.size.1 += child_layout.size.1;
                },
            }
        }        
    }

    node_layout
}

/// where a point measured inside a box lands on the screen. Text the terminal
/// is free to break begins every following row at column 0, so only its first
/// row is offset by the box.
pub fn flowed(start: Point, at: Point, width: u16) -> Point {
    let x = cmp::min(at.x, width);

    Point {
        x: if at.y == 0 { start.x + x } else { x },
        y: start.y + at.y,
    }
}

fn layout_leaf(
    tree: &Tree,
    state: State<'_>,
    leaf_id: Id<Node>,
    cursor: &mut Option<Point>,
    output: &mut Vec<(Id<Node>, Layout)>,
)
    -> Layout
{
    let leaf = &tree.nodes[leaf_id];

    debug_assert!(!leaf.style.hidden);

    let mut leaf_layout = Layout {
        range: state.range.start..state.range.start,
        size: (0, 0),
        padding: 0
    };

    if matches!(leaf.style.justify, Justify::End) {
        match state.parent_axis {
            Axis::Horizontal => {
                leaf_layout.range.start.x = state.range.end.x;
                leaf_layout.range.end.x = state.range.end.x;
            },
            Axis::Vertical => {
                leaf_layout.range.start.y = state.range.end.y;
                leaf_layout.range.end.y = state.range.end.y;
            }
        }
    }

    let avail = (
        state.range.end.x - state.range.start.x,
        state.range.end.y - state.range.start.y
    );

    let Some(measure) = state.space.measure(leaf_id, avail)
        else { return leaf_layout };

    match leaf.style.justify {
        justify @ (Justify::Start | Justify::End) => {
            assert_eq!(leaf.style.axis, state.parent_axis);
            assert!(!leaf.style.overflow);

            let (len, rem) = match state.parent_axis {
                Axis::Horizontal => (measure.cols, avail.0),
                Axis::Vertical => (measure.rows, avail.1),
            };
            let len = cmp::min(len, rem);

            debug_assert!(measure.cursor.is_none_or(|point|
                matches!(state.parent_axis, Axis::Horizontal) && point.x <= measure.cols));

            match (state.parent_axis, justify) {
                (Axis::Horizontal, Justify::Start) => {
                    leaf_layout.range.end.x += len;
                    leaf_layout.size.0 = len;
                    leaf_layout.size.1 = 1;
                },
                (Axis::Horizontal, Justify::End) => {
                    leaf_layout.range.start.x -= len;
                    leaf_layout.size.0 = len;
                    leaf_layout.size.1 = 1;
                },
                (Axis::Vertical, Justify::Start) => {
                    leaf_layout.range.end.y += len;
                    leaf_layout.size.0 = avail.0;
                    leaf_layout.size.1 = len;
                },
                (Axis::Vertical, Justify::End) => {
                    leaf_layout.range.start.y -= len;
                    leaf_layout.size.0 = avail.0;
                    leaf_layout.size.1 = len;
                },
                _ => unreachable!()
            }

            if let Some(point) = measure.cursor {
                *cursor = Some(Point {
                    x: leaf_layout.range.start.x + cmp::min(point.x, len),
                    y: leaf_layout.range.start.y
                });
            }
        }
        Justify::Stretch
            if matches!(state.parent_axis, Axis::Horizontal)
                && matches!(leaf.style.axis, Axis::Horizontal) =>
        {
            let rows = cmp::min(measure.rows, avail.1);

            if rows == 0 {
                return leaf_layout;
            }

            leaf_layout.range.end.x = state.range.end.x;
            leaf_layout.range.end.y = state.range.start.y + rows;
            leaf_layout.size = (avail.0, rows);

            // only a single row can leave cells unused on its right
            if rows == 1 {
                leaf_layout.padding = avail.0 - cmp::min(measure.cols, avail.0);
            }

            if let Some(point) = measure.cursor {
                // a leaf may draw past the rows it was given, in which case the
                // rest of the frame is pushed down, so the cursor keeps its row
                *cursor = Some(flowed(state.range.start, point, avail.0));
            }
        }
        Justify::Stretch if !leaf.style.overflow => {
            leaf_layout.range = state.range.clone();
            leaf_layout.size = avail;

            debug_assert!(measure.cursor.is_none());
        }
        Justify::Stretch => panic!("unsupported")
    }

    output.push((leaf_id, leaf_layout.clone()));
    leaf_layout
}
