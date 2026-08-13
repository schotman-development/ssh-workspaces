//! The recursive pane tree.
//!
//! This mirrors Herdr's `session.json` v3 layout node so the two tools stay
//! conceptually interchangeable — a tab is a binary tree of splits with panes at
//! the leaves, and the tree, not the geometry, is what gets persisted.
//!
//! Everything here is integer geometry over a local [`Rect`]. The crate stays
//! free of `ratatui` on purpose: the layout algorithm is the part most worth
//! unit-testing, and it should be testable without a terminal backend. The
//! client converts [`Rect`] to `ratatui::layout::Rect` at the render boundary.

use serde::{Deserialize, Serialize};

use crate::pane::PaneId;

/// Smallest share of a split either side may be squeezed to.
///
/// Below roughly a tenth, a pane is too small to hold a Yazi column or a Fresh
/// gutter, and the user has effectively closed it by accident with no visible
/// way back. Zoom is the way to get a full-screen pane, not resize.
pub const MIN_RATIO: f32 = 0.1;

/// How a split arranges its children.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dir {
    /// Children sit side by side; the divider between them is vertical.
    Horizontal,
    /// Children are stacked; the divider between them is horizontal.
    Vertical,
}

impl Dir {
    /// The direction a new sibling appears in when splitting this way.
    pub fn toward(self) -> Direction {
        match self {
            Dir::Horizontal => Direction::Right,
            Dir::Vertical => Direction::Down,
        }
    }
}

/// A focus-movement direction, in screen terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Down,
    Up,
    Right,
}

impl Direction {
    /// The split axis this direction moves along.
    pub fn axis(self) -> Dir {
        match self {
            Direction::Left | Direction::Right => Dir::Horizontal,
            Direction::Up | Direction::Down => Dir::Vertical,
        }
    }
}

/// An integer rectangle in terminal cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// One past the last column. Saturating, so a rect can never wrap around.
    pub fn right(&self) -> u16 {
        self.x.saturating_add(self.width)
    }

    /// One past the last row.
    pub fn bottom(&self) -> u16 {
        self.y.saturating_add(self.height)
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub fn area(&self) -> u32 {
        u32::from(self.width) * u32::from(self.height)
    }

    pub fn contains(&self, x: u16, y: u16) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    /// Centre times two, so the midpoint of an even-sized rect is exact.
    fn centre2(&self, dir: Dir) -> i32 {
        match dir {
            Dir::Horizontal => 2 * i32::from(self.x) + i32::from(self.width),
            Dir::Vertical => 2 * i32::from(self.y) + i32::from(self.height),
        }
    }

    /// Whether the two rects overlap on the axis perpendicular to a move.
    fn overlaps_on(&self, other: &Rect, dir: Dir) -> bool {
        match dir {
            Dir::Horizontal => self.x < other.right() && other.x < self.right(),
            Dir::Vertical => self.y < other.bottom() && other.y < self.bottom(),
        }
    }
}

/// A node of the pane tree.
///
/// `children` is a `Vec` because that is the shape of the persisted format, but
/// `sshw` only ever *constructs* binary splits: `ratio` is a single number, and
/// a single number can only describe one divider. A file that nonetheless
/// contains an n-ary split still renders sensibly — the first child takes
/// `ratio` and the rest share what is left equally — so hand-edited and
/// future-written sessions load instead of erroring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Node {
    Pane(PaneId),
    Split {
        dir: Dir,
        /// Share of the split's extent given to the first child.
        ratio: f32,
        children: Vec<Node>,
    },
}

impl Node {
    fn pane_id(&self) -> Option<PaneId> {
        match self {
            Node::Pane(id) => Some(*id),
            Node::Split { .. } => None,
        }
    }

    fn collect(&self, out: &mut Vec<PaneId>) {
        match self {
            Node::Pane(id) => out.push(*id),
            Node::Split { children, .. } => {
                for c in children {
                    c.collect(out);
                }
            }
        }
    }
}

/// The pane tree of one tab.
///
/// Empty is a real state: it is what a tab becomes the instant its last pane
/// closes, and [`crate::Session`] uses it as the signal to drop the tab.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Layout {
    root: Option<Node>,
}

impl Layout {
    /// A layout holding a single pane.
    pub fn new(first: PaneId) -> Self {
        Layout {
            root: Some(Node::Pane(first)),
        }
    }

    pub fn empty() -> Self {
        Layout { root: None }
    }

    /// Wrap an existing tree, e.g. one built by a test or read from disk.
    pub fn from_root(root: Node) -> Self {
        Layout { root: Some(root) }
    }

    pub fn root(&self) -> Option<&Node> {
        self.root.as_ref()
    }

    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    /// Every pane, in tree order (left/top to right/bottom). This is the order
    /// [`Layout::cycle`] walks and the order the sidebar lists panes in.
    pub fn panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        if let Some(root) = &self.root {
            root.collect(&mut out);
        }
        out
    }

    pub fn len(&self) -> usize {
        self.panes().len()
    }

    pub fn contains(&self, id: PaneId) -> bool {
        self.panes().contains(&id)
    }

    /// Split `target` in two, putting `new_pane` after it along `dir`.
    ///
    /// Returns `false` if `target` is not in this layout. An empty layout
    /// adopts `new_pane` as its only pane, which is what makes "split with
    /// nothing open" do the obvious thing.
    pub fn split(&mut self, target: PaneId, dir: Dir, new_pane: PaneId) -> bool {
        match &mut self.root {
            None => {
                self.root = Some(Node::Pane(new_pane));
                true
            }
            Some(root) => split_in(root, target, dir, new_pane),
        }
    }

    /// Remove a pane, collapsing any split left with a single child.
    ///
    /// The collapse is the whole reason this is not a one-liner: leaving a
    /// one-child split behind means the next resize acts on a divider that is
    /// not on screen, and the tree slowly fills with junk nodes that make
    /// round-tripping a session impossible.
    pub fn close(&mut self, target: PaneId) -> bool {
        let Some(root) = &mut self.root else {
            return false;
        };
        match remove_in(root, target) {
            Removal::NotFound => false,
            Removal::Done => true,
            Removal::RemoveMe => {
                self.root = None;
                true
            }
        }
    }

    /// Lay the tree out over `area`.
    ///
    /// Guarantees a perfect tiling: every cell of `area` belongs to exactly one
    /// pane, whatever the ratios and however odd the size. Rounding error is
    /// absorbed by computing cut positions cumulatively rather than sizes
    /// independently, so a 97-column area never leaves a 1-column seam.
    pub fn geometry(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        if let Some(root) = &self.root {
            place(root, area, &mut out);
        }
        out
    }

    /// Where a single pane sits, or `None` if it is not in this layout.
    pub fn rect_of(&self, area: Rect, id: PaneId) -> Option<Rect> {
        self.geometry(area)
            .into_iter()
            .find(|(p, _)| *p == id)
            .map(|(_, r)| r)
    }

    /// The pane a directional focus move should land on.
    ///
    /// Chooses by geometry, not by tree shape, because the tree shape is an
    /// implementation detail the user never sees: "the pane to my left" must
    /// mean the one that looks like it. Candidates that overlap the source on
    /// the perpendicular axis win over ones that do not, then the nearest edge
    /// wins, then the nearest centre.
    pub fn neighbour(&self, area: Rect, from: PaneId, dir: Direction) -> Option<PaneId> {
        let geom = self.geometry(area);
        let src = geom.iter().find(|(id, _)| *id == from).map(|(_, r)| *r)?;
        let perp = match dir.axis() {
            Dir::Horizontal => Dir::Vertical,
            Dir::Vertical => Dir::Horizontal,
        };

        let mut best: Option<(PaneId, (bool, i32, i32))> = None;
        for (id, r) in &geom {
            if *id == from || r.is_empty() {
                continue;
            }
            // Strictly on the correct side: touching edges count, overlapping
            // ones do not (they would let focus move to itself sideways).
            let past = match dir {
                Direction::Left => r.right() <= src.x,
                Direction::Right => r.x >= src.right(),
                Direction::Up => r.bottom() <= src.y,
                Direction::Down => r.y >= src.bottom(),
            };
            if !past {
                continue;
            }
            // Higher is closer, so a single `max` handles all four directions.
            let nearness = match dir {
                Direction::Left => i32::from(r.right()),
                Direction::Right => -i32::from(r.x),
                Direction::Up => i32::from(r.bottom()),
                Direction::Down => -i32::from(r.y),
            };
            let score = (
                r.overlaps_on(&src, perp),
                nearness,
                -(r.centre2(perp) - src.centre2(perp)).abs(),
            );
            if best.as_ref().is_none_or(|(_, b)| score > *b) {
                best = Some((*id, score));
            }
        }
        best.map(|(id, _)| id)
    }

    /// Next (or previous) pane in tree order, wrapping around.
    pub fn cycle(&self, from: PaneId, forward: bool) -> Option<PaneId> {
        let panes = self.panes();
        if panes.is_empty() {
            return None;
        }
        let i = panes.iter().position(|p| *p == from)?;
        let n = panes.len();
        let j = if forward {
            (i + 1) % n
        } else {
            (i + n - 1) % n
        };
        Some(panes[j])
    }

    /// Move the divider nearest `pane` along `dir` by `delta` of the split's
    /// extent, clamped to [`MIN_RATIO`].
    ///
    /// `delta` is signed in screen terms — positive grows the pane. Which side
    /// of the divider the pane is on decides whether that means raising or
    /// lowering the stored ratio, which is why this walks the path rather than
    /// just editing the parent.
    pub fn resize(&mut self, pane: PaneId, dir: Dir, delta: f32) -> bool {
        let Some(root) = &self.root else {
            return false;
        };
        let mut path = Vec::new();
        if !path_to(root, pane, &mut path) {
            return false;
        }
        // Walk back up from the pane to the first split on the right axis.
        for depth in (0..path.len()).rev() {
            let Some(node) = node_at_mut(self.root.as_mut().unwrap(), &path[..depth]) else {
                return false;
            };
            if let Node::Split {
                dir: d,
                ratio,
                children,
            } = node
            {
                if *d != dir || children.len() < 2 {
                    continue;
                }
                // First child grows when the ratio grows; the others shrink.
                let signed = if path[depth] == 0 { delta } else { -delta };
                *ratio = (*ratio + signed).clamp(MIN_RATIO, 1.0 - MIN_RATIO);
                return true;
            }
        }
        false
    }

    /// The ratio of the split that owns `pane` along `dir`, for tests and for
    /// showing a resize hint.
    pub fn ratio_at(&self, pane: PaneId, dir: Dir) -> Option<f32> {
        let root = self.root.as_ref()?;
        let mut path = Vec::new();
        if !path_to(root, pane, &mut path) {
            return None;
        }
        for depth in (0..path.len()).rev() {
            if let Some(Node::Split { dir: d, ratio, .. }) = node_at(root, &path[..depth])
                && *d == dir
            {
                return Some(*ratio);
            }
        }
        None
    }
}

fn split_in(node: &mut Node, target: PaneId, dir: Dir, new_pane: PaneId) -> bool {
    if node.pane_id() == Some(target) {
        *node = Node::Split {
            dir,
            ratio: 0.5,
            children: vec![Node::Pane(target), Node::Pane(new_pane)],
        };
        return true;
    }
    match node {
        Node::Pane(_) => false,
        // `any` short-circuits, so the first match wins and nothing else is
        // touched — pane ids are unique, so there is only ever one.
        Node::Split { children, .. } => children
            .iter_mut()
            .any(|c| split_in(c, target, dir, new_pane)),
    }
}

/// What a recursive removal asks its caller to do.
enum Removal {
    NotFound,
    /// Handled entirely below this level.
    Done,
    /// This node is now empty; the parent must drop it.
    RemoveMe,
}

fn remove_in(node: &mut Node, target: PaneId) -> Removal {
    match node {
        Node::Pane(id) => {
            if *id == target {
                Removal::RemoveMe
            } else {
                Removal::NotFound
            }
        }
        Node::Split { children, .. } => {
            for i in 0..children.len() {
                match remove_in(&mut children[i], target) {
                    Removal::NotFound => continue,
                    Removal::Done => return Removal::Done,
                    Removal::RemoveMe => {
                        children.remove(i);
                        return match children.len() {
                            // The split has outlived its purpose: replace it
                            // with its survivor so the tree matches what is
                            // actually on screen.
                            1 => {
                                *node = children.remove(0);
                                Removal::Done
                            }
                            0 => Removal::RemoveMe,
                            _ => Removal::Done,
                        };
                    }
                }
            }
            Removal::NotFound
        }
    }
}

fn place(node: &Node, area: Rect, out: &mut Vec<(PaneId, Rect)>) {
    match node {
        Node::Pane(id) => out.push((*id, area)),
        Node::Split {
            dir,
            ratio,
            children,
        } => {
            for (child, rect) in children
                .iter()
                .zip(divide(area, *dir, *ratio, children.len()))
            {
                place(child, rect, out);
            }
        }
    }
}

/// Cut `area` into `n` pieces along `dir`, tiling it exactly.
fn divide(area: Rect, dir: Dir, ratio: f32, n: usize) -> Vec<Rect> {
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![area];
    }
    let extent = u32::from(match dir {
        Dir::Horizontal => area.width,
        Dir::Vertical => area.height,
    });
    let ratio = if ratio.is_finite() {
        ratio.clamp(MIN_RATIO, 1.0 - MIN_RATIO)
    } else {
        0.5
    };
    let rest = (1.0 - ratio) / (n - 1) as f32;

    // Cumulative cut offsets, monotonic and ending exactly at `extent`. Deriving
    // sizes from cuts (rather than cuts from sizes) is what makes the tiling
    // gap-free regardless of rounding.
    let mut cuts = Vec::with_capacity(n + 1);
    cuts.push(0u32);
    let mut acc = 0f32;
    for k in 0..n {
        acc += if k == 0 { ratio } else { rest };
        let c = (extent as f32 * acc).round().clamp(0.0, extent as f32) as u32;
        cuts.push(c.max(cuts[k]));
    }
    *cuts.last_mut().unwrap() = extent;
    // The forced last cut can only ever grow, but be defensive about ordering.
    for k in (1..cuts.len()).rev() {
        if cuts[k - 1] > cuts[k] {
            cuts[k - 1] = cuts[k];
        }
    }

    (0..n)
        .map(|k| {
            let start = cuts[k] as u16;
            let size = (cuts[k + 1] - cuts[k]) as u16;
            match dir {
                Dir::Horizontal => Rect::new(area.x + start, area.y, size, area.height),
                Dir::Vertical => Rect::new(area.x, area.y + start, area.width, size),
            }
        })
        .collect()
}

/// Child indices from the root down to `target`.
fn path_to(node: &Node, target: PaneId, path: &mut Vec<usize>) -> bool {
    match node {
        Node::Pane(id) => *id == target,
        Node::Split { children, .. } => {
            for (i, child) in children.iter().enumerate() {
                path.push(i);
                if path_to(child, target, path) {
                    return true;
                }
                path.pop();
            }
            false
        }
    }
}

fn node_at<'a>(root: &'a Node, path: &[usize]) -> Option<&'a Node> {
    let mut node = root;
    for &i in path {
        match node {
            Node::Split { children, .. } => node = children.get(i)?,
            Node::Pane(_) => return None,
        }
    }
    Some(node)
}

fn node_at_mut<'a>(root: &'a mut Node, path: &[usize]) -> Option<&'a mut Node> {
    let mut node = root;
    for &i in path {
        match node {
            Node::Split { children, .. } => node = children.get_mut(i)?,
            Node::Pane(_) => return None,
        }
    }
    Some(node)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(n: u64) -> PaneId {
        PaneId(n)
    }

    /// `A | B` over `C`, in a 100x100 area:
    /// ```text
    /// +--------+--------+
    /// |   A    |   B    |
    /// +--------+--------+
    /// |        C        |
    /// +-----------------+
    /// ```
    fn three_pane() -> Layout {
        let mut l = Layout::new(p(1));
        l.split(p(1), Dir::Vertical, p(3)); // A over C
        l.split(p(1), Dir::Horizontal, p(2)); // A | B on top
        l
    }

    #[test]
    fn split_then_close_round_trips() {
        let original = Layout::new(p(1));
        let mut l = original.clone();

        l.split(p(1), Dir::Horizontal, p(2));
        l.split(p(2), Dir::Vertical, p(3));
        l.split(p(3), Dir::Horizontal, p(4));
        assert_eq!(l.panes(), vec![p(1), p(2), p(3), p(4)]);

        // Unwind in reverse and the tree must be *structurally* identical,
        // not merely equivalent.
        assert!(l.close(p(4)));
        assert!(l.close(p(3)));
        assert!(l.close(p(2)));
        assert_eq!(l, original);
    }

    #[test]
    fn closing_out_of_order_also_round_trips() {
        let mut l = three_pane();
        assert!(l.close(p(1)));
        assert!(l.close(p(3)));
        assert_eq!(l, Layout::new(p(2)));
    }

    #[test]
    fn closing_a_child_collapses_the_split() {
        let mut l = Layout::new(p(1));
        l.split(p(1), Dir::Horizontal, p(2));
        l.close(p(2));
        // Not `Split { children: [Pane(1)] }` — the split must be gone.
        assert_eq!(l.root(), Some(&Node::Pane(p(1))));
    }

    #[test]
    fn collapse_propagates_through_nesting() {
        let mut l = three_pane();
        l.close(p(2)); // top row loses B, so the row itself must vanish
        assert_eq!(
            l.root(),
            Some(&Node::Split {
                dir: Dir::Vertical,
                ratio: 0.5,
                children: vec![Node::Pane(p(1)), Node::Pane(p(3))],
            })
        );
        l.close(p(1));
        assert_eq!(l.root(), Some(&Node::Pane(p(3))));
    }

    #[test]
    fn closing_the_last_pane_empties_the_layout() {
        let mut l = Layout::new(p(1));
        assert!(l.close(p(1)));
        assert!(l.is_empty());
        assert!(l.geometry(Rect::new(0, 0, 80, 24)).is_empty());
        assert!(!l.close(p(1)), "closing twice must not panic or lie");
    }

    #[test]
    fn closing_an_unknown_pane_changes_nothing() {
        let mut l = three_pane();
        let before = l.clone();
        assert!(!l.close(p(99)));
        assert_eq!(l, before);
    }

    #[test]
    fn geometry_is_the_expected_three_pane_arrangement() {
        let area = Rect::new(0, 0, 100, 100);
        let g: std::collections::HashMap<_, _> = three_pane().geometry(area).into_iter().collect();
        assert_eq!(g[&p(1)], Rect::new(0, 0, 50, 50));
        assert_eq!(g[&p(2)], Rect::new(50, 0, 50, 50));
        assert_eq!(g[&p(3)], Rect::new(0, 50, 100, 50));
    }

    #[test]
    fn geometry_tiles_the_area_exactly() {
        // Deliberately awkward: prime-ish dimensions, five panes, skewed ratios.
        let mut l = Layout::new(p(1));
        l.split(p(1), Dir::Horizontal, p(2));
        l.split(p(2), Dir::Vertical, p(3));
        l.split(p(3), Dir::Horizontal, p(4));
        l.split(p(1), Dir::Vertical, p(5));
        l.resize(p(1), Dir::Horizontal, 0.17);
        l.resize(p(3), Dir::Vertical, -0.23);

        for area in [
            Rect::new(0, 0, 97, 43),
            Rect::new(3, 7, 1, 1),
            Rect::new(0, 0, 8, 5),
            Rect::new(11, 2, 200, 61),
        ] {
            let geom = l.geometry(area);
            assert_eq!(geom.len(), 5, "every pane must be placed");

            let mut seen = vec![0u8; area.area() as usize];
            for (id, r) in &geom {
                assert!(
                    r.x >= area.x && r.right() <= area.right(),
                    "{id} escaped {area:?}"
                );
                assert!(
                    r.y >= area.y && r.bottom() <= area.bottom(),
                    "{id} escaped {area:?}"
                );
                for y in r.y..r.bottom() {
                    for x in r.x..r.right() {
                        let i = usize::from(y - area.y) * usize::from(area.width)
                            + usize::from(x - area.x);
                        seen[i] += 1;
                    }
                }
            }
            assert!(
                seen.iter().all(|c| *c == 1),
                "area {area:?} is not tiled exactly once: {geom:?}"
            );
        }
    }

    #[test]
    fn directional_focus_picks_the_geometric_neighbour() {
        let area = Rect::new(0, 0, 100, 100);
        let l = three_pane();

        assert_eq!(l.neighbour(area, p(1), Direction::Right), Some(p(2)));
        assert_eq!(l.neighbour(area, p(2), Direction::Left), Some(p(1)));
        assert_eq!(l.neighbour(area, p(1), Direction::Down), Some(p(3)));
        assert_eq!(l.neighbour(area, p(2), Direction::Down), Some(p(3)));
        // Nothing above the top row, nothing left of the left column.
        assert_eq!(l.neighbour(area, p(1), Direction::Up), None);
        assert_eq!(l.neighbour(area, p(1), Direction::Left), None);
        assert_eq!(l.neighbour(area, p(3), Direction::Down), None);
    }

    #[test]
    fn upward_focus_prefers_the_horizontally_nearest_pane() {
        // Skew the top row so C's centre is unambiguously closer to B.
        let area = Rect::new(0, 0, 100, 100);
        let mut l = three_pane();
        l.resize(p(1), Dir::Horizontal, -0.2); // A is 30 wide, B is 70
        let g: std::collections::HashMap<_, _> = l.geometry(area).into_iter().collect();
        assert_eq!(g[&p(1)].width, 30);
        assert_eq!(l.neighbour(area, p(3), Direction::Up), Some(p(2)));

        l.resize(p(1), Dir::Horizontal, 0.5); // A is 80 wide, B is 20
        assert_eq!(l.neighbour(area, p(3), Direction::Up), Some(p(1)));
    }

    #[test]
    fn directional_focus_prefers_overlapping_panes_over_nearer_edges() {
        // Left column tall; right column split in two. From the bottom-right
        // pane, "left" is the tall pane even though it starts further away.
        let mut l = Layout::new(p(1));
        l.split(p(1), Dir::Horizontal, p(2));
        l.split(p(2), Dir::Vertical, p(3));
        let area = Rect::new(0, 0, 40, 20);
        assert_eq!(l.neighbour(area, p(3), Direction::Left), Some(p(1)));
        assert_eq!(l.neighbour(area, p(3), Direction::Up), Some(p(2)));
        assert_eq!(l.neighbour(area, p(1), Direction::Right), Some(p(2)));
    }

    #[test]
    fn cycle_walks_tree_order_and_wraps() {
        let l = three_pane();
        assert_eq!(l.panes(), vec![p(1), p(2), p(3)]);
        assert_eq!(l.cycle(p(1), true), Some(p(2)));
        assert_eq!(l.cycle(p(3), true), Some(p(1)));
        assert_eq!(l.cycle(p(1), false), Some(p(3)));
        assert_eq!(l.cycle(p(99), true), None);

        let single = Layout::new(p(7));
        assert_eq!(single.cycle(p(7), true), Some(p(7)));
    }

    #[test]
    fn resize_is_signed_by_side_and_clamped() {
        let mut l = Layout::new(p(1));
        l.split(p(1), Dir::Horizontal, p(2));

        assert!(l.resize(p(1), Dir::Horizontal, 0.2));
        assert!((l.ratio_at(p(1), Dir::Horizontal).unwrap() - 0.7).abs() < 1e-6);
        // Growing the *second* pane lowers the same ratio.
        assert!(l.resize(p(2), Dir::Horizontal, 0.2));
        assert!((l.ratio_at(p(1), Dir::Horizontal).unwrap() - 0.5).abs() < 1e-6);

        // Clamped: a pane can never be squeezed out of existence.
        for _ in 0..20 {
            l.resize(p(1), Dir::Horizontal, 0.5);
        }
        let r = l.ratio_at(p(1), Dir::Horizontal).unwrap();
        assert!((MIN_RATIO..=1.0 - MIN_RATIO).contains(&r), "{r}");

        // Wrong axis, and unknown panes, are no-ops rather than panics.
        assert!(!l.resize(p(1), Dir::Vertical, 0.1));
        assert!(!l.resize(p(99), Dir::Horizontal, 0.1));
    }

    #[test]
    fn resize_targets_the_nearest_divider_on_that_axis() {
        let mut l = three_pane();
        // C only has the outer vertical divider above it.
        assert!(l.resize(p(3), Dir::Vertical, 0.1));
        assert!(!l.resize(p(3), Dir::Horizontal, 0.1));
        // A has both: its own row divider, and the outer one.
        assert!(l.resize(p(1), Dir::Horizontal, 0.1));
        assert!(l.resize(p(1), Dir::Vertical, 0.1));
    }

    #[test]
    fn split_on_an_empty_layout_adopts_the_pane() {
        let mut l = Layout::empty();
        assert!(l.split(p(99), Dir::Horizontal, p(1)));
        assert_eq!(l, Layout::new(p(1)));
    }

    #[test]
    fn nary_splits_from_disk_still_tile() {
        // We never build these, but a Herdr-written or hand-edited file might.
        let l = Layout::from_root(Node::Split {
            dir: Dir::Horizontal,
            ratio: 0.4,
            children: vec![Node::Pane(p(1)), Node::Pane(p(2)), Node::Pane(p(3))],
        });
        let geom = l.geometry(Rect::new(0, 0, 100, 10));
        assert_eq!(geom[0].1, Rect::new(0, 0, 40, 10));
        assert_eq!(geom[1].1, Rect::new(40, 0, 30, 10));
        assert_eq!(geom[2].1, Rect::new(70, 0, 30, 10));
    }

    #[test]
    fn layout_serde_round_trip() {
        let l = three_pane();
        let json = serde_json::to_string(&l).unwrap();
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);

        let empty = Layout::empty();
        assert_eq!(serde_json::to_string(&empty).unwrap(), "null");
        assert_eq!(serde_json::from_str::<Layout>("null").unwrap(), empty);
    }
}
