//! Icon coordinates in 1/256 of a tile. Rows are indexed separately for viewport queries.
use crate::model::Entry;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

pub const UNIT: i32 = 256;
const LIMIT: i32 = 64_000 * UNIT;

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(from = "[i32; 2]")]
pub struct Point(pub i32, pub i32);

impl From<[i32; 2]> for Point {
    fn from([x, y]: [i32; 2]) -> Self {
        Self(x.clamp(0, LIMIT), y.clamp(0, LIMIT))
    }
}

impl Point {
    pub fn from_cells(x: f32, y: f32) -> Self {
        Self(
            (x * UNIT as f32).round().clamp(0., LIMIT as f32) as i32,
            (y * UNIT as f32).round().clamp(0., LIMIT as f32) as i32,
        )
    }
    fn cell(self) -> (i32, i32) {
        ((self.0 + UNIT / 2) / UNIT, (self.1 + UNIT / 2) / UNIT)
    }
    fn at((x, y): (i32, i32)) -> Self {
        Self(x * UNIT, y * UNIT)
    }
}

// Visit translations in Manhattan distance order, starting at the requested cell.
// Ties prefer the same row, then the upper row. Coordinates are always nonnegative.
fn offsets() -> impl Iterator<Item = (i32, i32)> {
    (0i32..).flat_map(|r| {
        (0..=r).flat_map(move |dy| {
            let dx = r - dy;
            [(dx, dy), (-dx, dy), (dx, -dy), (-dx, -dy)]
                .into_iter()
                .enumerate()
                .filter(move |(i, _)| (*i % 2 == 0 || dx != 0) && (*i < 2 || dy != 0))
                .map(|(_, p)| p)
        })
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Canvas {
    pub columns: usize,
    pub snap: bool,
    /// Ratio of initial flowing tile width to the minimum width at that zoom.
    pub stretch: f32,
    pub points: BTreeMap<String, Point>,
}

impl Canvas {
    pub fn empty(columns: usize, stretch: f32) -> Self {
        Self {
            snap: true,
            columns: columns.clamp(1, 20_000),
            stretch: stretch.clamp(1., 1.6),
            points: Default::default(),
        }
    }

    pub fn valid(&self) -> bool {
        let mut occupied = HashSet::new();
        (1..=20_000).contains(&self.columns)
            && (1.0..=1.601).contains(&self.stretch)
            && self.points.len() <= super::arrangements::MAX_ITEMS
            && self.points.iter().all(|(n, p)| {
                super::arrangements::valid_name(n)
                    && (0..=LIMIT).contains(&p.0)
                    && (0..=LIMIT).contains(&p.1)
                    && (!self.snap || (*p == Point::at(p.cell()) && occupied.insert(*p)))
            })
    }

    pub fn reconcile(&mut self, entries: &[Entry], hidden: bool) -> bool {
        let mut names: HashMap<_, _> = entries
            .iter()
            .filter_map(|e| Some((super::arrangements::key(e.path.file_name()?), e)))
            .collect();
        let before = self.points.len();
        self.points.retain(|n, _| names.remove(n).is_some());
        if names.is_empty() {
            return before != self.points.len();
        }
        let mut missing: Vec<_> = names.into_iter().collect();
        missing.sort_unstable_by(|(_, a), (_, b)| {
            (!hidden && a.hidden)
                .cmp(&(!hidden && b.hidden))
                .then_with(|| crate::query::natural_cmp(&a.name, &b.name))
                .then_with(|| a.path.cmp(&b.path))
        });
        let mut occupied: HashSet<_> = self.points.values().map(|p| p.cell()).collect();
        let cols = self.columns as i32;
        // Continue just after the last item in the original flowing strip. Items
        // placed far outside that strip do not force new icons off the canvas.
        let mut slot = occupied
            .iter()
            .filter(|(x, _)| *x < cols)
            .map(|(x, y)| i64::from(*y) * i64::from(cols) + i64::from(*x) + 1)
            .max()
            .unwrap_or(0);
        for (n, _) in missing {
            loop {
                if slot / i64::from(cols) > i64::from(LIMIT / UNIT) {
                    slot = 0;
                }
                let cell = (
                    (slot % i64::from(cols)) as i32,
                    (slot / i64::from(cols)) as i32,
                );
                slot += 1;
                if occupied.insert(cell) {
                    self.points.insert(n, Point::at(cell));
                    break;
                }
            }
        }
        true
    }

    pub fn point(&self, path: &Path) -> Option<Point> {
        self.points
            .get(&super::arrangements::key(path.file_name()?))
            .copied()
    }

    // A bounded canvas has at most MAX_ITEMS occupied cells. The nearest-cell
    // searches here and in land therefore always find space in the 64,001² grid.
    pub fn receive(&mut self, moved: Vec<(String, Point)>) {
        for (n, _) in &moved {
            self.points.remove(n);
        }
        let mut busy: HashSet<_> = self.points.values().map(|p| p.cell()).collect();
        for (n, p) in moved {
            if self.points.len() >= super::arrangements::MAX_ITEMS {
                break;
            }
            let point = if self.snap {
                let (x, y) = p.cell();
                Point::at(
                    offsets()
                        .map(|(dx, dy)| (x + dx, y + dy))
                        .find(|&(x, y)| {
                            (0..=LIMIT / UNIT).contains(&x)
                                && (0..=LIMIT / UNIT).contains(&y)
                                && busy.insert((x, y))
                        })
                        .unwrap(),
                )
            } else {
                p
            };
            self.points.insert(n, point);
        }
    }

    /// Place the actual top-level outputs of a completed transfer (including
    /// conflict-renamed files). A canceled or skipped source has no output.
    pub fn land(&mut self, dir: &Path, outputs: &[std::path::PathBuf], at: Point) {
        let names: Vec<_> = outputs
            .iter()
            .filter(|p| p.parent() == Some(dir))
            .filter_map(|p| p.file_name().map(super::arrangements::key))
            .collect();
        for n in &names {
            self.points.remove(n);
        }
        let mut occupied: HashSet<_> = self.points.values().map(|p| p.cell()).collect();
        let (x, y) = at.cell();
        let mut cells = offsets()
            .map(|(dx, dy)| (x + dx, y + dy))
            .filter(|&(x, y)| (0..=LIMIT / UNIT).contains(&x) && (0..=LIMIT / UNIT).contains(&y));
        for (i, n) in names.into_iter().enumerate() {
            if self.points.len() >= super::arrangements::MAX_ITEMS {
                break;
            }
            let point = if !self.snap && i == 0 {
                at
            } else {
                Point::at(cells.find(|&c| occupied.insert(c)).unwrap())
            };
            occupied.insert(point.cell());
            self.points.insert(n, point);
        }
    }

    pub fn clean(&mut self) {
        let mut busy = HashSet::new();
        let mut ordered: Vec<_> = self.points.iter_mut().collect();
        // Keep icons that already own an exact cell before resolving collisions.
        ordered.sort_by_key(|(_, p)| ((**p != Point::at(p.cell())), p.1, p.0));
        let mut searches = HashMap::new();
        for (_, p) in ordered {
            let (x, y) = p.cell();
            let iter = searches.entry((x, y)).or_insert_with(offsets);
            if let Some(cell) = iter.map(|(dx, dy)| (x + dx, y + dy)).find(|&(x, y)| {
                (0..=LIMIT / UNIT).contains(&x)
                    && (0..=LIMIT / UNIT).contains(&y)
                    && busy.insert((x, y))
            }) {
                *p = Point::at(cell);
            }
        }
    }
}

/// Obstacles do not change between pointer-motion events in one drag.
#[derive(Debug)]
pub struct MovePlan {
    moving: Vec<(String, Point)>,
    cells: HashSet<(i32, i32)>,
    busy: HashSet<(i32, i32)>,
    min: Point,
    max: Point,
    snap: bool,
}

impl MovePlan {
    pub fn new<'a>(canvas: &Canvas, paths: impl Iterator<Item = &'a Path>) -> Self {
        let names: HashSet<_> = paths
            .filter_map(|p| p.file_name().map(super::arrangements::key))
            .collect();
        let mut plan = Self {
            moving: Vec::new(),
            cells: HashSet::new(),
            busy: HashSet::new(),
            min: Point(LIMIT, LIMIT),
            max: Point::default(),
            snap: canvas.snap,
        };
        for (n, p) in &canvas.points {
            if names.contains(n) {
                plan.moving.push((n.clone(), *p));
                plan.min.0 = plan.min.0.min(p.0);
                plan.min.1 = plan.min.1.min(p.1);
                plan.max.0 = plan.max.0.max(p.0);
                plan.max.1 = plan.max.1.max(p.1);
                if canvas.snap {
                    plan.cells.insert(p.cell());
                }
            } else if canvas.snap {
                plan.busy.insert(p.cell());
            }
        }
        plan
    }

    pub fn delta(&self, anchor: Point, target: Point) -> Point {
        if self.moving.is_empty() {
            return Point::default();
        }
        let dx = (target.0 - anchor.0).clamp(-self.min.0, LIMIT - self.max.0);
        let dy = (target.1 - anchor.1).clamp(-self.min.1, LIMIT - self.max.1);
        if !self.snap {
            return Point(dx, dy);
        }
        let base = (
            (dx as f32 / UNIT as f32).round() as i32,
            (dy as f32 / UNIT as f32).round() as i32,
        );
        // The original translation is valid, giving an exact upper bound for
        // the nearest collision-free translation even for an irregular group.
        offsets()
            .take_while(|(x, y)| x.abs() + y.abs() <= base.0.abs() + base.1.abs())
            .map(|(x, y)| (base.0 + x, base.1 + y))
            .find(|&(x, y)| {
                let (dx, dy) = (x * UNIT, y * UNIT);
                if dx < -self.min.0
                    || dy < -self.min.1
                    || dx > LIMIT - self.max.0
                    || dy > LIMIT - self.max.1
                {
                    return false;
                }
                if self.busy.len() < self.cells.len() {
                    self.busy
                        .iter()
                        .all(|&(a, b)| !self.cells.contains(&(a - x, b - y)))
                } else {
                    self.cells
                        .iter()
                        .all(|&(a, b)| !self.busy.contains(&(a + x, b + y)))
                }
            })
            .map(Point::at)
            .unwrap_or_default()
    }

    pub fn apply(&self, canvas: &mut Canvas, delta: Point) {
        for (name, p) in &self.moving {
            canvas
                .points
                .insert(name.clone(), Point(p.0 + delta.0, p.1 + delta.1));
        }
    }
}

#[derive(Default, Debug)]
pub struct SpatialIndex {
    pub points: Vec<Point>,
    rows: BTreeMap<i32, Vec<usize>>,
    pub extent: Point,
}

impl SpatialIndex {
    pub fn new(points: Vec<Point>) -> Self {
        let mut index = Self {
            points,
            ..Default::default()
        };
        for (i, p) in index.points.iter().enumerate() {
            index.extent.0 = index.extent.0.max(p.0 + UNIT);
            index.extent.1 = index.extent.1.max(p.1 + UNIT);
            index.rows.entry(p.1 / UNIT).or_default().push(i);
        }
        for row in index.rows.values_mut() {
            row.sort_unstable_by_key(|&i| (index.points[i].0, i));
        }
        index
    }

    pub fn intersect(&self, min: Point, max: Point) -> Vec<usize> {
        let mut hits = vec![];
        for (_, row) in self
            .rows
            .range((min.1.saturating_sub(UNIT) / UNIT)..=(max.1 / UNIT))
        {
            let left = row.partition_point(|&i| self.points[i].0 + UNIT < min.0);
            let right = row.partition_point(|&i| self.points[i].0 <= max.0);
            hits.extend(
                row[left..right]
                    .iter()
                    .copied()
                    .filter(|&i| self.points[i].1 <= max.1 && self.points[i].1 + UNIT >= min.1),
            );
        }
        hits.sort_unstable();
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scene(names: &[(&str, i32, i32)]) -> Canvas {
        let mut c = Canvas::empty(4, 1.25);
        c.points
            .extend(names.iter().map(|&(n, x, y)| (n.into(), Point::at((x, y)))));
        c
    }

    #[test]
    fn rigid_snap_skips_obstacles_and_free_drag_keeps_fractional_offsets() {
        let mut c = scene(&[("a", 0, 0), ("b", 1, 1), ("obstacle", 3, 2)]);
        let paths = [Path::new("/x/a"), Path::new("/x/b")];
        let plan = MovePlan::new(&c, paths.into_iter());
        let delta = plan.delta(Point::default(), Point::at((2, 1)));
        assert_eq!(delta, Point::at((3, 1)));
        plan.apply(&mut c, delta);
        assert!(c.valid());
        assert_eq!(c.points["b"], Point::at((4, 2)));
        c.snap = false;
        let plan = MovePlan::new(&c, paths.into_iter());
        let delta = plan.delta(c.points["a"], Point(UNIT + 37, 8));
        plan.apply(&mut c, delta);
        assert_eq!(c.points["a"], Point(UNIT + 37, 8));
        assert_eq!(c.points["b"], Point(2 * UNIT + 37, UNIT + 8));
    }

    #[test]
    fn clean_preserves_exact_cells_and_lands_actual_outputs_only() {
        let mut c = scene(&[("a", 0, 0), ("b", 0, 0), ("c", 1, 0)]);
        c.snap = false;
        c.points.insert("b".into(), Point(5, 2));
        c.clean();
        assert_eq!(c.points["a"], Point::at((0, 0)));
        assert_eq!(c.points["b"], Point::at((0, 1)));
        c.snap = true;
        c.land(
            Path::new("/r"),
            &["/r/a (copy)".into(), "/r/new".into(), "/r/new/child".into()],
            Point(5, 8),
        );
        assert_eq!(c.points.len(), 5);
        assert!(c.valid());
        assert!(!c.points.contains_key("child"));
        let before = c.clone();
        c.clean();
        assert_eq!(c, before);
    }

    #[test]
    fn index_skips_offscreen_columns_and_accounts_for_fractional_rows() {
        let mut pts: Vec<_> = (0..20_000)
            .map(|i| Point(i % 1000 * UNIT + i % 3, i / 1000 * UNIT + i % 77))
            .collect();
        pts[3] = Point(11, 12);
        let idx = SpatialIndex::new(pts.clone());
        for (min, max) in [
            (Point(0, 0), Point(5 * UNIT, 2 * UNIT)),
            (
                Point(870 * UNIT, 3 * UNIT + 100),
                Point(878 * UNIT, 5 * UNIT),
            ),
        ] {
            let expected: Vec<_> = pts
                .iter()
                .enumerate()
                .filter(|(_, p)| {
                    p.0 + UNIT >= min.0 && p.0 <= max.0 && p.1 + UNIT >= min.1 && p.1 <= max.1
                })
                .map(|(i, _)| i)
                .collect();
            assert_eq!(idx.intersect(min, max), expected);
        }
    }

    #[test]
    fn reconcile_appends_new_items_after_the_original_strip_and_drops_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = vec![];
        for n in ["item10", "item2", "old"] {
            let p = dir.path().join(n);
            std::fs::write(&p, "").unwrap();
            entries.push(Entry::from_path(&p).unwrap());
        }
        let mut c = scene(&[("old", 2, 3), ("gone", 2, 1)]);
        assert!(c.reconcile(&entries, true));
        assert_eq!(c.points["old"], Point::at((2, 3)));
        assert_eq!(c.points["item2"], Point::at((3, 3)));
        assert_eq!(c.points["item10"], Point::at((0, 4)));
        assert!(!c.points.contains_key("gone"));
        assert!(!c.reconcile(&entries, true));
    }
}
