//! Drawing a model's data-flow graph in the terminal, and exporting it.
//!
//! The layout is a small layered (Sugiyama-style) one, enough for the dozen
//! nodes the model is asked for:
//!
//! 1. Cycles are broken with a depth-first search; the edges that close them
//!    are listed under the drawing instead of being drawn.
//! 2. Nodes are layered by longest path, top to bottom, with sources pulled
//!    down next to what they feed.
//! 3. Edges that skip layers pass through one-cell dummy nodes.
//! 4. A few barycenter sweeps order each layer to cut crossings.
//! 5. Nodes are placed left to right, each near the middle of its parents.
//!
//! Edges leave a box's bottom border and enter the next layer from above,
//! routed through a gutter with one horizontal track per bend. Lines are kept
//! as direction bits per cell and turned into box-drawing characters at the
//! end, so joins and crossings come out right without special cases.
//!
//! Nothing here knows about ratatui: [`Drawing::rows`] hands back plain text
//! runs with a highlight flag, which the UI styles.

use crate::ai::{Flow, FlowEdge};
use crate::split::FilePatch;

/// Columns between neighbouring boxes in a layer.
const GAP: usize = 4;
/// Longest node label drawn inside a box, in characters.
const MAX_NODE: usize = 24;
/// Longest edge label drawn beside an arrow, in characters.
const MAX_EDGE: usize = 20;

/// Where one of an edge's hunk ids points in the diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkRef {
    /// The hunk id as the model cited it, e.g. `2.1`.
    pub id: String,
    /// The file's path as git reported it.
    pub path: String,
    /// The hunk's index within the file.
    pub hunk: usize,
    /// The hunk's `@@` header line, empty for a whole-file change.
    pub header: String,
}

/// A data-flow graph ready to show: the model's answer, where each edge's
/// hunks live, and the drawing.
#[derive(Debug, Clone)]
pub struct Graph {
    pub flow: Flow,
    /// Per edge, the hunks it cites, resolved against the patch set.
    pub links: Vec<Vec<HunkRef>>,
    pub drawing: Drawing,
}

impl Graph {
    /// Lay out a cleaned flow (see [`crate::ai::clean_flow`]) and resolve its
    /// hunk ids against the patches it was drawn from.
    pub fn new(flow: Flow, patches: &[FilePatch]) -> Self {
        let links = flow
            .edges
            .iter()
            .map(|edge| resolve(&edge.hunks, patches))
            .collect();
        let drawing = Drawing::new(&flow);
        Self {
            flow,
            links,
            drawing,
        }
    }

    /// The label of the node with this id, or the id itself.
    fn label<'a>(&'a self, id: &'a str) -> &'a str {
        self.flow
            .nodes
            .iter()
            .find(|node| node.id == id)
            .map_or(id, |node| node.label.as_str())
    }

    /// One edge as a line of the list under the drawing:
    /// `3. from ──label──▶ to  note  [1.2, 3]`.
    pub fn edge_line(&self, index: usize) -> String {
        let Some(edge) = self.flow.edges.get(index) else {
            return String::new();
        };
        let mut out = format!(
            "{:>2}. {} ──{}──▶ {}",
            index + 1,
            self.label(&edge.from),
            edge.label,
            self.label(&edge.to)
        );
        if let Some(note) = &edge.note {
            out.push_str("   ");
            out.push_str(note);
        }
        if !edge.hunks.is_empty() {
            out.push_str(&format!("   [{}]", edge.hunks.join(", ")));
        }
        if self.drawing.undrawn.get(index).copied().unwrap_or(false) {
            out.push_str("   (loops back: not drawn)");
        }
        out
    }

    /// The graph as a Mermaid flowchart, for pasting where Mermaid renders.
    pub fn mermaid(&self) -> String {
        to_mermaid(&self.flow)
    }
}

/// Resolve hunk ids to places in the diff, skipping ids that name nothing.
fn resolve(ids: &[String], patches: &[FilePatch]) -> Vec<HunkRef> {
    let mut out = Vec::new();
    for id in ids {
        'files: for (file, patch) in patches.iter().enumerate() {
            for (hunk, slice) in patch.hunks.iter().enumerate() {
                if patch.id(file, hunk) == *id {
                    out.push(HunkRef {
                        id: id.clone(),
                        path: patch.path.clone(),
                        hunk,
                        header: slice.header.clone(),
                    });
                    break 'files;
                }
            }
        }
    }
    out
}

/// The flow as a Mermaid `flowchart TD`, with the summary as a comment.
pub fn to_mermaid(flow: &Flow) -> String {
    fn quote(text: &str) -> String {
        let flat: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        format!("\"{}\"", flat.replace('"', "#quot;"))
    }
    let index = |id: &str| flow.nodes.iter().position(|node| node.id == id);
    let mut out = String::new();
    if !flow.summary.is_empty() {
        let summary: String = flow
            .summary
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        out.push_str(&format!("%% {summary}\n"));
    }
    out.push_str("flowchart TD\n");
    for (i, node) in flow.nodes.iter().enumerate() {
        out.push_str(&format!("    n{i}[{}]\n", quote(&node.label)));
    }
    for edge in &flow.edges {
        let (Some(from), Some(to)) = (index(&edge.from), index(&edge.to)) else {
            continue;
        };
        if edge.label.is_empty() {
            out.push_str(&format!("    n{from} --> n{to}\n"));
        } else {
            out.push_str(&format!("    n{from} -->|{}| n{to}\n", quote(&edge.label)));
        }
    }
    out
}

// ------------------------------------------------------------------- layout

const UP: u8 = 1;
const DOWN: u8 = 2;
const LEFT: u8 = 4;
const RIGHT: u8 = 8;

#[derive(Debug, Clone, Default)]
struct Cell {
    /// Which directions lines leave this cell in.
    mask: u8,
    /// Text that takes the place of any line: a label, an arrowhead.
    text: Option<char>,
    /// The edges drawn through this cell, for highlighting.
    edges: Vec<usize>,
}

impl Cell {
    fn is_empty(&self) -> bool {
        self.mask == 0 && self.text.is_none()
    }

    fn glyph(&self) -> char {
        if let Some(c) = self.text {
            return c;
        }
        let vertical = self.mask & (UP | DOWN);
        let horizontal = self.mask & (LEFT | RIGHT);
        match (vertical, horizontal) {
            (0, 0) => ' ',
            (_, 0) => '│',
            (0, _) => '─',
            (DOWN, RIGHT) => '┌',
            (DOWN, LEFT) => '┐',
            (UP, RIGHT) => '└',
            (UP, LEFT) => '┘',
            (DOWN, _) => '┬',
            (UP, _) => '┴',
            (_, RIGHT) => '├',
            (_, LEFT) => '┤',
            _ => '┼',
        }
    }
}

/// A node of the layered graph: one of the flow's, or a dummy carrying a
/// long edge through a layer.
#[derive(Debug, Clone)]
struct Vertex {
    layer: usize,
    /// The flow node it stands for; `None` for a dummy.
    node: Option<usize>,
    /// The label drawn in the box (empty for a dummy).
    text: String,
    width: usize,
    x: usize,
}

impl Vertex {
    fn center(&self) -> usize {
        self.x + self.width / 2
    }
}

/// One hop of an edge between adjacent layers.
#[derive(Debug, Clone)]
struct Hop {
    from: usize,
    to: usize,
    edge: usize,
}

/// A laid-out, drawn graph: a grid of cells plus the edges left out of it.
#[derive(Debug, Clone, Default)]
pub struct Drawing {
    grid: Vec<Vec<Cell>>,
    /// Per edge: true when it closes a cycle (or is a self-loop) and so
    /// appears only in the edge list.
    pub undrawn: Vec<bool>,
}

impl Drawing {
    pub fn new(flow: &Flow) -> Self {
        let count = flow.nodes.len();
        let index = |id: &str| flow.nodes.iter().position(|node| node.id == id);
        let pairs: Vec<Option<(usize, usize)>> = flow
            .edges
            .iter()
            .map(|edge: &FlowEdge| Some((index(&edge.from)?, index(&edge.to)?)))
            .collect();
        let undrawn = back_edges(count, &pairs);
        if count == 0 {
            return Self {
                grid: Vec::new(),
                undrawn,
            };
        }
        let forward: Vec<(usize, usize, usize)> = pairs
            .iter()
            .enumerate()
            .filter_map(|(edge, pair)| {
                let (from, to) = (*pair)?;
                (!undrawn[edge]).then_some((from, to, edge))
            })
            .collect();
        let layer = layers(count, &forward);

        // Vertices: every flow node, then dummies for edges that skip layers.
        let mut vertices: Vec<Vertex> = flow
            .nodes
            .iter()
            .enumerate()
            .map(|(i, node)| {
                let text = truncate(&node.label, MAX_NODE);
                let width = text.chars().count() + 4;
                Vertex {
                    layer: layer[i],
                    node: Some(i),
                    text,
                    width,
                    x: 0,
                }
            })
            .collect();
        let mut hops: Vec<Hop> = Vec::new();
        for &(from, to, edge) in &forward {
            let mut previous = from;
            for between in layer[from] + 1..layer[to] {
                vertices.push(Vertex {
                    layer: between,
                    node: None,
                    text: String::new(),
                    width: 1,
                    x: 0,
                });
                let dummy = vertices.len() - 1;
                hops.push(Hop {
                    from: previous,
                    to: dummy,
                    edge,
                });
                previous = dummy;
            }
            hops.push(Hop {
                from: previous,
                to,
                edge,
            });
        }

        let depth = layer.iter().max().map_or(1, |deepest| deepest + 1);
        let order = order_layers(&vertices, &hops, depth);
        place(&mut vertices, &hops, &order);

        Self {
            grid: draw(&vertices, &hops, &order, flow),
            undrawn,
        }
    }

    /// Every row as runs of text, each flagged when it belongs to `selected`.
    /// Trailing blanks are trimmed.
    pub fn rows(&self, selected: Option<usize>) -> Vec<Vec<(String, bool)>> {
        self.grid
            .iter()
            .map(|row| {
                let end = row
                    .iter()
                    .rposition(|cell| !cell.is_empty())
                    .map_or(0, |last| last + 1);
                let mut runs: Vec<(String, bool)> = Vec::new();
                for cell in &row[..end] {
                    let lit = selected.is_some_and(|edge| cell.edges.contains(&edge));
                    match runs.last_mut() {
                        Some((text, flag)) if *flag == lit => text.push(cell.glyph()),
                        _ => runs.push((cell.glyph().to_string(), lit)),
                    }
                }
                runs
            })
            .collect()
    }

    /// The drawing as plain text, one line per row.
    #[cfg(test)]
    pub fn text(&self) -> String {
        self.rows(None)
            .into_iter()
            .map(|runs| runs.into_iter().map(|(text, _)| text).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit - 1).collect();
    out.push('…');
    out
}

/// Mark the edges that close a cycle, found by a depth-first search in node
/// order. Self-loops and edges with unknown ends count too.
fn back_edges(count: usize, pairs: &[Option<(usize, usize)>]) -> Vec<bool> {
    fn visit(node: usize, pairs: &[Option<(usize, usize)>], state: &mut [u8], back: &mut [bool]) {
        state[node] = 1;
        for (edge, pair) in pairs.iter().enumerate() {
            let Some((from, to)) = *pair else {
                continue;
            };
            if from != node {
                continue;
            }
            match state[to] {
                0 => visit(to, pairs, state, back),
                1 => back[edge] = true,
                _ => {}
            }
        }
        state[node] = 2;
    }
    let mut back: Vec<bool> = pairs.iter().map(Option::is_none).collect();
    let mut state = vec![0u8; count];
    for node in 0..count {
        if state[node] == 0 {
            visit(node, pairs, &mut state, &mut back);
        }
    }
    back
}

/// Each node's layer: the longest path to it from a source, with sources then
/// moved down to sit just above the nearest node they feed.
fn layers(count: usize, edges: &[(usize, usize, usize)]) -> Vec<usize> {
    let mut incoming = vec![0usize; count];
    for &(_, to, _) in edges {
        incoming[to] += 1;
    }
    let sources: Vec<bool> = incoming.iter().map(|&n| n == 0).collect();
    let mut ready: Vec<usize> = (0..count).filter(|&n| incoming[n] == 0).collect();
    let mut layer = vec![0usize; count];
    let mut cursor = 0;
    while cursor < ready.len() {
        let node = ready[cursor];
        cursor += 1;
        for &(from, to, _) in edges {
            if from != node {
                continue;
            }
            layer[to] = layer[to].max(layer[node] + 1);
            incoming[to] -= 1;
            if incoming[to] == 0 {
                ready.push(to);
            }
        }
    }
    for node in (0..count).filter(|&n| sources[n]) {
        let nearest = edges
            .iter()
            .filter(|&&(from, _, _)| from == node)
            .map(|&(_, to, _)| layer[to])
            .min();
        if let Some(nearest) = nearest {
            layer[node] = nearest - 1;
        }
    }
    layer
}

/// Order the vertices within each layer by a few barycenter sweeps.
fn order_layers(vertices: &[Vertex], hops: &[Hop], depth: usize) -> Vec<Vec<usize>> {
    let mut order: Vec<Vec<usize>> = vec![Vec::new(); depth];
    for (i, vertex) in vertices.iter().enumerate() {
        order[vertex.layer].push(i);
    }
    let mut position = vec![0usize; vertices.len()];
    let reindex = |order: &Vec<Vec<usize>>, position: &mut Vec<usize>| {
        for layer in order {
            for (at, &vertex) in layer.iter().enumerate() {
                position[vertex] = at;
            }
        }
    };
    reindex(&order, &mut position);
    for sweep in 0..4 {
        let downward = sweep % 2 == 0;
        let layers: Vec<usize> = if downward {
            (1..depth).collect()
        } else {
            (0..depth.saturating_sub(1)).rev().collect()
        };
        for layer in layers {
            let mut keyed: Vec<(f64, usize)> = order[layer]
                .iter()
                .map(|&vertex| {
                    let neighbours: Vec<usize> = hops
                        .iter()
                        .filter_map(|hop| {
                            if downward && hop.to == vertex {
                                Some(position[hop.from])
                            } else if !downward && hop.from == vertex {
                                Some(position[hop.to])
                            } else {
                                None
                            }
                        })
                        .collect();
                    let key = if neighbours.is_empty() {
                        position[vertex] as f64
                    } else {
                        neighbours.iter().sum::<usize>() as f64 / neighbours.len() as f64
                    };
                    (key, vertex)
                })
                .collect();
            keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
            order[layer] = keyed.into_iter().map(|(_, vertex)| vertex).collect();
            reindex(&order, &mut position);
        }
    }
    order
}

/// Give every vertex a column: left to right within its layer, each as near
/// the middle of its parents as the vertices before it allow.
fn place(vertices: &mut [Vertex], hops: &[Hop], order: &[Vec<usize>]) {
    for layer in order {
        let mut cursor = 0usize;
        for &vertex in layer {
            let parents: Vec<usize> = hops
                .iter()
                .filter(|hop| hop.to == vertex)
                .map(|hop| vertices[hop.from].center())
                .collect();
            let half = vertices[vertex].width / 2;
            let wanted = if parents.is_empty() {
                cursor
            } else {
                (parents.iter().sum::<usize>() / parents.len()).saturating_sub(half)
            };
            let x = wanted.max(cursor);
            vertices[vertex].x = x;
            cursor = x + vertices[vertex].width + GAP;
        }
    }
}

/// Spread `count` ports along a vertex's border, left to right.
fn ports(vertex: &Vertex, count: usize) -> Vec<usize> {
    if vertex.node.is_none() || count == 0 {
        return vec![vertex.x; count];
    }
    let inner = vertex.width - 2;
    (0..count)
        .map(|i| vertex.x + 1 + ((i + 1) * inner / (count + 1)).min(inner - 1))
        .collect()
}

/// Add a straight line between two cells in the same row or column, owned by
/// `edge` when it is one. The ends get only the direction pointing inward,
/// so lines that meet merge into corners and junctions.
fn line(
    grid: &mut [Vec<Cell>],
    (r1, c1): (usize, usize),
    (r2, c2): (usize, usize),
    edge: Option<usize>,
) {
    let mut mark = |r: usize, c: usize, bits: u8| {
        let cell = &mut grid[r][c];
        cell.mask |= bits;
        if let Some(edge) = edge
            && !cell.edges.contains(&edge)
        {
            cell.edges.push(edge);
        }
    };
    if r1 == r2 {
        let (a, b) = (c1.min(c2), c1.max(c2));
        for c in a..=b {
            let mut bits = 0;
            if c > a {
                bits |= LEFT;
            }
            if c < b {
                bits |= RIGHT;
            }
            mark(r1, c, bits);
        }
    } else {
        let (a, b) = (r1.min(r2), r1.max(r2));
        for r in a..=b {
            let mut bits = 0;
            if r > a {
                bits |= UP;
            }
            if r < b {
                bits |= DOWN;
            }
            mark(r, c1, bits);
        }
    }
}

/// Draw boxes, dummies, routed hops, arrowheads and edge labels.
fn draw(vertices: &[Vertex], hops: &[Hop], order: &[Vec<usize>], flow: &Flow) -> Vec<Vec<Cell>> {
    // Ports, sorted so hops leave and arrive in the order of their far ends.
    let mut out_port = vec![0usize; hops.len()];
    let mut in_port = vec![0usize; hops.len()];
    for (v, vertex) in vertices.iter().enumerate() {
        let mut leaving: Vec<usize> = (0..hops.len()).filter(|&h| hops[h].from == v).collect();
        leaving.sort_by_key(|&h| vertices[hops[h].to].center());
        for (h, x) in leaving.iter().zip(ports(vertex, leaving.len())) {
            out_port[*h] = x;
        }
        let mut arriving: Vec<usize> = (0..hops.len()).filter(|&h| hops[h].to == v).collect();
        arriving.sort_by_key(|&h| vertices[hops[h].from].center());
        for (h, x) in arriving.iter().zip(ports(vertex, arriving.len())) {
            in_port[*h] = x;
        }
    }
    // A lone arrival drops straight down when the source port is over the box
    // (or, for a dummy, when its one departure can rise straight up).
    for (v, vertex) in vertices.iter().enumerate() {
        let arriving: Vec<usize> = (0..hops.len()).filter(|&h| hops[h].to == v).collect();
        let [h] = arriving[..] else {
            continue;
        };
        if vertex.node.is_some() {
            if out_port[h] > vertex.x && out_port[h] + 1 < vertex.x + vertex.width {
                in_port[h] = out_port[h];
            }
        } else {
            let source = &vertices[hops[h].from];
            if source.node.is_some()
                && vertex.x > source.x
                && vertex.x + 1 < source.x + source.width
                && (0..hops.len())
                    .filter(|&o| hops[o].from == hops[h].from)
                    .count()
                    == 1
            {
                out_port[h] = vertex.x;
            }
        }
    }

    // Tracks per gutter: bending hops share a row when their spans are apart.
    let mut track = vec![0usize; hops.len()];
    let mut tracks = vec![0usize; order.len()];
    for (layer, count) in tracks.iter_mut().enumerate() {
        let mut bending: Vec<usize> = (0..hops.len())
            .filter(|&h| vertices[hops[h].from].layer == layer && out_port[h] != in_port[h])
            .collect();
        bending.sort_by_key(|&h| out_port[h].min(in_port[h]));
        let mut ends: Vec<usize> = Vec::new();
        for h in bending {
            let (start, end) = (out_port[h].min(in_port[h]), out_port[h].max(in_port[h]));
            let free = ends.iter().position(|&last| last + 2 < start);
            let slot = match free {
                Some(slot) => slot,
                None => {
                    ends.push(0);
                    ends.len() - 1
                }
            };
            ends[slot] = end;
            track[h] = slot;
        }
        *count = ends.len();
    }

    // Rows: each layer is three rows, then its gutter of tracks, a label row
    // and an arrow row.
    let mut top = vec![0usize; order.len()];
    for layer in 1..order.len() {
        top[layer] = top[layer - 1] + 3 + tracks[layer - 1] + 2;
    }
    let height = top.last().map_or(0, |last| last + 3);
    let width = vertices
        .iter()
        .map(|vertex| vertex.x + vertex.width)
        .max()
        .unwrap_or(0)
        + MAX_EDGE
        + 2;
    let mut grid = vec![vec![Cell::default(); width]; height];

    for vertex in vertices {
        let (y, x) = (top[vertex.layer], vertex.x);
        if vertex.node.is_none() {
            continue;
        }
        let right = x + vertex.width - 1;
        line(&mut grid, (y, x), (y, right), None);
        line(&mut grid, (y + 2, x), (y + 2, right), None);
        line(&mut grid, (y, x), (y + 2, x), None);
        line(&mut grid, (y, right), (y + 2, right), None);
        for (i, c) in vertex.text.chars().enumerate() {
            grid[y + 1][x + 2 + i].text = Some(c);
        }
    }
    // A dummy is a vertical line through its layer, owned by its edge.
    for (h, hop) in hops.iter().enumerate() {
        let dummy = &vertices[hop.to];
        if dummy.node.is_none() {
            let y = top[dummy.layer];
            line(
                &mut grid,
                (y, in_port[h]),
                (y + 2, in_port[h]),
                Some(hop.edge),
            );
        }
    }

    // Labels go in after every line, so one never covers a later leg.
    let mut labels: Vec<(usize, usize, usize)> = Vec::new();
    for (h, hop) in hops.iter().enumerate() {
        let source = &vertices[hop.from];
        let target = &vertices[hop.to];
        let (xs, xt) = (out_port[h], in_port[h]);
        let start = top[source.layer] + 2;
        let real = target.node.is_some();
        // A real target is entered through an arrowhead above its border; a
        // dummy's own line picks the hop up at its top row.
        let end = if real {
            top[target.layer] - 1
        } else {
            top[target.layer]
        };
        let edge = Some(hop.edge);
        if xs == xt {
            line(&mut grid, (start, xs), (end, xs), edge);
        } else {
            let row = top[source.layer] + 3 + track[h];
            line(&mut grid, (start, xs), (row, xs), edge);
            line(&mut grid, (row, xs), (row, xt), edge);
            line(&mut grid, (row, xt), (end, xt), edge);
        }
        if real {
            grid[end][xt].text = Some('▼');
            labels.push((end - 1, xt, hop.edge));
        }
    }
    for (row, x, edge) in labels {
        let text = truncate(&flow.edges[edge].label, MAX_EDGE);
        put_label(&mut grid, row, x, &text, edge);
    }
    grid
}

/// Write an edge's label beside its final leg, to the right when there is
/// room and to the left otherwise. A label with no room is left out: the edge
/// list under the drawing still names it.
fn put_label(grid: &mut [Vec<Cell>], row: usize, x: usize, text: &str, edge: usize) {
    let length = text.chars().count();
    if length == 0 {
        return;
    }
    let fits = |grid: &[Vec<Cell>], from: usize, to: usize| {
        to < grid[row].len() && (from..=to).all(|c| grid[row][c].is_empty())
    };
    // One blank column on each side keeps it clear of other legs.
    let start = if fits(grid, x + 1, x + length + 2) {
        x + 2
    } else if x >= length + 2 && fits(grid, x - length - 2, x - 1) {
        x - length - 1
    } else {
        return;
    };
    for (i, c) in text.chars().enumerate() {
        let cell = &mut grid[row][start + i];
        cell.text = Some(c);
        cell.edges.push(edge);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::FlowNode;

    fn node(id: &str) -> FlowNode {
        FlowNode {
            id: id.into(),
            label: id.into(),
            kind: None,
        }
    }

    fn edge(from: &str, to: &str, label: &str) -> FlowEdge {
        FlowEdge {
            from: from.into(),
            to: to.into(),
            label: label.into(),
            note: None,
            hunks: Vec::new(),
        }
    }

    fn flow(nodes: &[&str], edges: &[(&str, &str, &str)]) -> Flow {
        Flow {
            summary: "test".into(),
            nodes: nodes.iter().map(|id| node(id)).collect(),
            edges: edges
                .iter()
                .map(|(from, to, label)| edge(from, to, label))
                .collect(),
        }
    }

    fn layered(flow: &Flow) -> Vec<usize> {
        let pairs: Vec<(usize, usize, usize)> = flow
            .edges
            .iter()
            .enumerate()
            .map(|(e, edge)| {
                let index = |id: &str| flow.nodes.iter().position(|n| n.id == id).unwrap();
                (index(&edge.from), index(&edge.to), e)
            })
            .collect();
        layers(flow.nodes.len(), &pairs)
    }

    #[test]
    fn a_chain_takes_one_layer_per_node() {
        let chain = flow(&["a", "b", "c"], &[("a", "b", "x"), ("b", "c", "y")]);
        assert_eq!(layered(&chain), vec![0, 1, 2]);
    }

    #[test]
    fn a_diamond_meets_in_the_last_layer() {
        let diamond = flow(
            &["a", "b", "c", "d"],
            &[
                ("a", "b", ""),
                ("a", "c", ""),
                ("b", "d", ""),
                ("c", "d", ""),
            ],
        );
        assert_eq!(layered(&diamond), vec![0, 1, 1, 2]);
    }

    #[test]
    fn a_source_sits_just_above_what_it_feeds() {
        let late = flow(
            &["a", "b", "c", "s"],
            &[("a", "b", ""), ("b", "c", ""), ("s", "c", "")],
        );
        assert_eq!(layered(&late), vec![0, 1, 2, 1]);
    }

    #[test]
    fn a_cycle_is_listed_not_drawn() {
        let cycle = flow(
            &["a", "b", "c"],
            &[
                ("a", "b", ""),
                ("b", "c", ""),
                ("c", "a", ""),
                ("b", "b", ""),
            ],
        );
        let drawing = Drawing::new(&cycle);
        assert_eq!(drawing.undrawn, vec![false, false, true, true]);
    }

    #[test]
    fn a_chain_draws_boxes_arrows_and_labels() {
        let chain = flow(
            &["load", "parse", "show"],
            &[("load", "parse", "bytes"), ("parse", "show", "Tree")],
        );
        let text = Drawing::new(&chain).text();
        for wanted in [
            "┌──────┐",
            "│ load │",
            "▼",
            "bytes",
            "Tree",
            "│ show │",
            "┬",
        ] {
            assert!(text.contains(wanted), "missing {wanted:?} in\n{text}");
        }
        // Three boxes, two arrows.
        assert_eq!(text.matches('▼').count(), 2);
        assert_eq!(text.matches('┌').count(), 3);
    }

    #[test]
    fn a_long_edge_passes_through_the_middle_layer() {
        let skip = flow(
            &["a", "b", "c"],
            &[("a", "b", ""), ("b", "c", ""), ("a", "c", "skip")],
        );
        let drawing = Drawing::new(&skip);
        let text = drawing.text();
        assert_eq!(text.matches('▼').count(), 3, "{text}");
        // The skipping edge owns cells in every layer's rows.
        let lit: usize = drawing
            .rows(Some(2))
            .iter()
            .filter(|runs| runs.iter().any(|(_, lit)| *lit))
            .count();
        assert!(lit >= 8, "{text}");
    }

    #[test]
    fn selected_edges_are_flagged() {
        let pair = flow(&["a", "b"], &[("a", "b", "x")]);
        let drawing = Drawing::new(&pair);
        assert!(drawing.rows(None).iter().flatten().all(|(_, lit)| !lit));
        let lit: String = drawing
            .rows(Some(0))
            .into_iter()
            .flatten()
            .filter(|(_, lit)| *lit)
            .map(|(text, _)| text)
            .collect();
        assert!(lit.contains('▼') && lit.contains('x'), "{lit}");
    }

    #[test]
    fn mermaid_quotes_labels_and_lists_every_edge() {
        let mut graph = flow(&["a", "b"], &[("a", "b", "say \"hi\""), ("b", "a", "")]);
        graph.nodes[0].label = "Config::load".into();
        let mermaid = to_mermaid(&graph);
        assert!(mermaid.starts_with("%% test\nflowchart TD\n"));
        assert!(mermaid.contains("n0[\"Config::load\"]"));
        assert!(mermaid.contains("n0 -->|\"say #quot;hi#quot;\"| n1"));
        assert!(mermaid.contains("n1 --> n0"));
        assert_eq!(mermaid.matches("-->").count(), 2);
    }

    #[test]
    fn hunk_ids_resolve_to_paths() {
        let patch = "diff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@ fn a\n-a\n+b\n@@ -9 +9 @@ fn z\n-y\n+z\n";
        let patches = crate::split::split_patch(patch);
        let mut cited = flow(&["a", "b"], &[("a", "b", "")]);
        cited.edges[0].hunks = vec!["1.2".into(), "7.1".into()];
        let graph = Graph::new(cited, &patches);
        assert_eq!(graph.links[0].len(), 1);
        assert_eq!(graph.links[0][0].path, "x.rs");
        assert_eq!(graph.links[0][0].hunk, 1);
        assert!(graph.edge_line(0).contains("a ────▶ b"));
        assert!(graph.edge_line(0).contains("[1.2, 7.1]"));
    }
}
