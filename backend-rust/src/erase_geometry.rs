//! Clip a stroke centerline against the continuous sweep of a circular eraser.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EraserSample {
    pub x: f64,
    pub y: f64,
    pub radius: f64,
}

impl Point {
    fn difference(self, other: Self) -> Self {
        Self {
            x: self.x - other.x,
            y: self.y - other.y,
        }
    }

    fn dot(self, other: Self) -> f64 {
        self.x.mul_add(other.x, self.y * other.y)
    }

    fn interpolate(self, other: Self, t: f64) -> Self {
        if t == 0.0 {
            return self;
        }
        if t == 1.0 {
            return other;
        }
        Self {
            x: (other.x - self.x).mul_add(t, self.x),
            y: (other.y - self.y).mul_add(t, self.y),
        }
    }
}

impl EraserSample {
    fn center(self) -> Point {
        Point {
            x: self.x,
            y: self.y,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum EraseOutcome {
    Unchanged,
    Fragments(Vec<Vec<Point>>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EraseLimit {
    Checks,
    Fragments,
    Points,
}

/// Share one budget across all candidate strokes in the same operation.
pub struct EraseBudget {
    checks: usize,
    fragments: usize,
    points: usize,
}

impl EraseBudget {
    pub fn new(max_checks: usize, max_fragments: usize, max_points: usize) -> Self {
        Self {
            checks: max_checks,
            fragments: max_fragments,
            points: max_points,
        }
    }

    fn charge_checks(&mut self, point_count: usize, sample_count: usize) -> Result<(), EraseLimit> {
        // Per edge: one scan step, one check per sample disk and one per sweep segment.
        let checks = sample_count
            .checked_mul(2)
            .and_then(|per_edge| per_edge.checked_mul(point_count))
            .ok_or(EraseLimit::Checks)?;
        self.checks = self.checks.checked_sub(checks).ok_or(EraseLimit::Checks)?;
        Ok(())
    }

    fn store_fragment(
        &mut self,
        fragments: &mut Vec<Vec<Point>>,
        fragment: &mut Vec<Point>,
    ) -> Result<(), EraseLimit> {
        if fragment.len() < 2 {
            fragment.clear();
            return Ok(());
        }
        if self.fragments == 0 {
            return Err(EraseLimit::Fragments);
        }
        self.fragments -= 1;
        self.points -= fragment.len();
        fragments.push(std::mem::take(fragment));
        Ok(())
    }
}

/// Return the visible fragments in source order, or an error without partial
/// geometry. Discard the whole operation if any candidate exceeds its budget.
/// Validate finite coordinates and nonnegative widths and radii at the call site.
/// The eraser radius is inflated by half the stroke width. An isolated tangency
/// does not cut a fragment; positive-length contact does.
pub fn erase_polyline(
    points: &[Point],
    path: &[EraserSample],
    stroke_width: f64,
    budget: &mut EraseBudget,
) -> Result<EraseOutcome, EraseLimit> {
    if points.is_empty() || path.is_empty() {
        return Ok(EraseOutcome::Unchanged);
    }
    budget.charge_checks(points.len(), path.len())?;
    let half_width = stroke_width * 0.5;
    if points.iter().all(|p| *p == points[0]) {
        let intervals = erased_intervals(points[0], points[0], path, half_width);
        return Ok(if intervals.is_empty() {
            EraseOutcome::Unchanged
        } else {
            EraseOutcome::Fragments(Vec::new())
        });
    }

    let mut fragments = Vec::new();
    let mut changed = false;
    let mut fragment = Vec::new();
    for (i, edge) in points.windows(2).enumerate() {
        let [start, end] = [edge[0], edge[1]];
        if start == end {
            continue;
        }

        let intervals = erased_intervals(start, end, path, half_width);
        if !changed {
            if intervals.is_empty() {
                continue;
            }
            for p in &points[..=i] {
                append_point(&mut fragment, *p, budget.points)?;
            }
            changed = true;
        }
        let mut visible_from: f64 = 0.0;
        for (from, to) in intervals {
            if from > visible_from {
                append_visible(&mut fragment, start, end, visible_from, from, budget.points)?;
            }
            budget.store_fragment(&mut fragments, &mut fragment)?;
            visible_from = visible_from.max(to);
        }
        if visible_from < 1.0 {
            append_visible(&mut fragment, start, end, visible_from, 1.0, budget.points)?;
        }
    }
    if !changed {
        return Ok(EraseOutcome::Unchanged);
    }
    budget.store_fragment(&mut fragments, &mut fragment)?;
    Ok(EraseOutcome::Fragments(fragments))
}

fn append_visible(
    fragment: &mut Vec<Point>,
    start: Point,
    end: Point,
    from: f64,
    to: f64,
    limit: usize,
) -> Result<(), EraseLimit> {
    for point in [start.interpolate(end, from), start.interpolate(end, to)] {
        append_point(fragment, point, limit)?;
    }
    Ok(())
}

fn append_point(fragment: &mut Vec<Point>, point: Point, limit: usize) -> Result<(), EraseLimit> {
    if fragment.last() != Some(&point) {
        // One scratch point is allowed: an isolated point is not output.
        if fragment.len() >= limit.max(1) {
            return Err(EraseLimit::Points);
        }
        fragment.push(point);
    }
    Ok(())
}

fn erased_intervals(
    start: Point,
    end: Point,
    path: &[EraserSample],
    half_width: f64,
) -> Vec<(f64, f64)> {
    let mut intervals = Vec::new();
    for sample in path {
        let radius = sample.radius + half_width;
        append_hits(
            &mut intervals,
            start.difference(sample.center()),
            end.difference(sample.center()),
            radius,
            radius,
            0.0,
            1.0,
        );
    }
    for pair in path.windows(2) {
        let [first, second] = [pair[0], pair[1]];
        let velocity = second.center().difference(first.center());
        let r0 = first.radius + half_width;
        let dr = second.radius - first.radius;
        let curvature = velocity.dot(velocity) - dr * dr;
        if curvature <= 0.0 {
            // The minimum over the segment is at an endpoint already checked.
            continue;
        }
        // For stroke position P(t), the squared distance less squared radius
        // is quadratic in eraser position u. Its unconstrained minimum is
        // u = ((P(t) - first.center) · velocity + r0 * dr) / curvature.
        let projection = |point: Point| point.difference(first.center()).dot(velocity) + r0 * dr;
        let n0 = projection(start);
        let n1 = projection(end);
        let (lo, hi) = if n0 == n1 {
            if n0 < 0.0 || n0 > curvature {
                continue;
            }
            (0.0, 1.0)
        } else {
            let t0 = -n0 / (n1 - n0);
            let t1 = (curvature - n0) / (n1 - n0);
            (t0.min(t1).max(0.0), t0.max(t1).min(1.0))
        };
        if lo >= hi {
            continue;
        }
        let at = |t: f64| {
            let u = ((n1 - n0).mul_add(t, n0) / curvature).clamp(0.0, 1.0);
            let center = first.center().interpolate(second.center(), u);
            (
                start.interpolate(end, t).difference(center),
                dr.mul_add(u, r0),
            )
        };
        let (from, radius_from) = at(lo);
        let (to, radius_to) = at(hi);
        append_hits(&mut intervals, from, to, radius_from, radius_to, lo, hi);
    }

    intervals.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let mut union: Vec<(f64, f64)> = Vec::new();
    for (from, to) in intervals {
        if let Some(last) = union.last_mut()
            && from <= last.1 + 8.0 * f64::EPSILON
        {
            last.1 = last.1.max(to);
            continue;
        }
        union.push((from, to));
    }
    union
}

/// Find where the squared norm of a linearly interpolated offset is at most
/// the square of the linearly interpolated radius. The negative set is the
/// union of intervals between its roots at which the polynomial is negative.
fn append_hits(
    intervals: &mut Vec<(f64, f64)>,
    from: Point,
    to: Point,
    radius_from: f64,
    radius_to: f64,
    lo: f64,
    hi: f64,
) {
    let delta = to.difference(from);
    let dr = radius_to - radius_from;
    let a = delta.dot(delta) - dr * dr;
    let b = 2.0 * (from.dot(delta) - radius_from * dr);
    let c = from.dot(from) - radius_from * radius_from;
    let mut cuts = [0.0, 1.0, 1.0, 1.0];
    if a == 0.0 {
        if b != 0.0 {
            cuts[1] = (-c / b).clamp(0.0, 1.0);
        }
    } else {
        let discriminant = b.mul_add(b, -4.0 * a * c);
        if discriminant > 0.0 {
            // The sign choice avoids subtracting nearly equal numbers.
            let q = -0.5 * (b + discriminant.sqrt().copysign(b));
            cuts[1] = (q / a).clamp(0.0, 1.0);
            cuts[2] = (c / q).clamp(0.0, 1.0);
        } else if discriminant == 0.0 && a < 0.0 {
            cuts[1] = (-0.5 * b / a).clamp(0.0, 1.0);
        }
    }
    cuts.sort_unstable_by(f64::total_cmp);
    for pair in cuts.windows(2) {
        let [left, right] = [pair[0], pair[1]];
        if left < right {
            let mid = (left + right) * 0.5;
            let residual = a.mul_add(mid, b).mul_add(mid, c);
            // A zero polynomial describes positive-length boundary contact.
            if residual < 0.0 || (a == 0.0 && b == 0.0 && c == 0.0) {
                intervals.push((to_source_t(lo, hi, left), to_source_t(lo, hi, right)));
            }
        }
    }
}

fn to_source_t(lo: f64, hi: f64, t: f64) -> f64 {
    if t == 1.0 {
        hi
    } else {
        (hi - lo).mul_add(t, lo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible_fragments(points: &[Point], path: &[EraserSample], width: f64) -> Vec<Vec<Point>> {
        let mut budget = EraseBudget::new(100_000, 100_000, 100_000);
        match erase_polyline(points, path, width, &mut budget).unwrap() {
            EraseOutcome::Unchanged if points.is_empty() => Vec::new(),
            EraseOutcome::Unchanged => vec![points.to_vec()],
            EraseOutcome::Fragments(fragments) => fragments,
        }
    }

    fn point(x: f64, y: f64) -> Point {
        Point { x, y }
    }

    fn eraser(x: f64, y: f64, radius: f64) -> EraserSample {
        EraserSample { x, y, radius }
    }

    fn near(actual: Point, expected: Point) {
        assert!(
            (actual.x - expected.x).abs() < 1e-10,
            "{actual:?} != {expected:?}"
        );
        assert!(
            (actual.y - expected.y).abs() < 1e-10,
            "{actual:?} != {expected:?}"
        );
    }

    #[test]
    fn clips_sparse_stroke_with_inflated_radius() {
        let stroke = [point(-20.0, 0.0), point(20.0, 0.0)];
        let result = visible_fragments(&stroke, &[eraser(0.0, 0.0, 2.0)], 2.0);
        assert_eq!(result.len(), 2);
        near(result[0][1], point(-3.0, 0.0));
        near(result[1][0], point(3.0, 0.0));
        assert_eq!(result[0][0], stroke[0]);
        assert_eq!(result[1][1], stroke[1]);
    }

    #[test]
    fn sweep_fills_gap_between_samples() {
        let stroke = [point(0.0, -20.0), point(0.0, 20.0)];
        let path = [eraser(-10.0, 0.0, 2.0), eraser(10.0, 0.0, 2.0)];
        let result = visible_fragments(&stroke, &path, 0.0);
        assert_eq!(result.len(), 2);
        near(result[0][1], point(0.0, -2.0));
        near(result[1][0], point(0.0, 2.0));
    }

    #[test]
    fn varying_radius_intersects_the_sloped_sweep_boundary() {
        let stroke = [point(5.0, -20.0), point(5.0, 20.0)];
        let path = [eraser(0.0, 0.0, 1.0), eraser(10.0, 0.0, 5.0)];
        let result = visible_fragments(&stroke, &path, 0.0);
        let boundary = 3.0 / (1.0_f64 - 0.4 * 0.4).sqrt();
        assert_eq!(result.len(), 2);
        near(result[0][1], point(5.0, -boundary));
        near(result[1][0], point(5.0, boundary));
        assert_eq!(result, visible_fragments(&stroke, &[path[1], path[0]], 0.0));
    }

    #[test]
    fn larger_disk_contains_the_remaining_sweep() {
        let stroke = [point(0.0, -20.0), point(0.0, 20.0)];
        let large = eraser(0.0, 0.0, 5.0);
        let expected = visible_fragments(&stroke, &[large], 0.0);
        for small in [
            eraser(0.0, 0.0, 1.0),
            eraser(2.0, 0.0, 1.0),
            eraser(4.0, 0.0, 1.0),
        ] {
            assert_eq!(visible_fragments(&stroke, &[large, small], 0.0), expected);
        }
    }

    #[test]
    fn boundary_contact_requires_nonzero_stroke_length() {
        let stroke = [point(-10.0, 2.0), point(0.0, 2.0), point(10.0, 2.0)];
        assert_eq!(
            visible_fragments(&stroke, &[eraser(0.0, 0.0, 2.0)], 0.0),
            vec![stroke]
        );
        let path = [eraser(-2.0, 0.0, 2.0), eraser(2.0, 0.0, 2.0)];
        let result = visible_fragments(&stroke, &path, 0.0);
        assert_eq!(result.len(), 2);
        near(result[0][1], point(-2.0, 2.0));
        near(result[1][0], point(2.0, 2.0));
    }

    #[test]
    fn fragments_join_across_source_vertices_and_stay_separate_across_hits() {
        let stroke = [
            point(-12.0, 0.0),
            point(-10.0, 0.0),
            point(-10.0, 0.0),
            point(-5.0, 0.0),
            point(0.0, 0.0),
            point(5.0, 0.0),
            point(12.0, 0.0),
        ];
        let path = [eraser(-5.0, 0.0, 2.0), eraser(5.0, 0.0, 2.0)];
        let result = visible_fragments(&stroke, &path, 0.0);
        assert_eq!(result.len(), 2);
        assert_eq!(&result[0][..2], &stroke[..2]);
        near(result[0][2], point(-7.0, 0.0));
        near(result[1][0], point(7.0, 0.0));
        assert_eq!(result[1][1], stroke[6]);
        assert_eq!(
            visible_fragments(&stroke, &[eraser(0.0, 100.0, 2.0)], 0.0),
            vec![stroke]
        );
    }

    #[test]
    fn empty_single_and_repeated_points_are_supported() {
        let dot = [point(1.0, 0.0); 2];
        let hit = [eraser(0.0, 0.0, 1.0)];
        assert!(visible_fragments(&[], &hit, 0.0).is_empty());
        assert!(visible_fragments(&dot[..1], &hit, 0.0).is_empty());
        assert!(visible_fragments(&dot, &hit, 0.0).is_empty());
        assert_eq!(visible_fragments(&dot, &[], 0.0), vec![dot]);
        assert_eq!(
            visible_fragments(&dot, &[eraser(4.0, 0.0, 1.0)], 0.0),
            vec![dot]
        );
    }

    #[test]
    fn full_coverage_and_multiple_disconnected_hits() {
        let stroke = [point(-10.0, 0.0), point(10.0, 0.0)];
        assert!(visible_fragments(&stroke, &[eraser(0.0, 0.0, 11.0)], 0.0).is_empty());
        let path = [
            eraser(-5.0, 0.0, 1.0),
            eraser(-5.0, 5.0, 1.0),
            eraser(5.0, 5.0, 1.0),
            eraser(5.0, 0.0, 1.0),
        ];
        let result = visible_fragments(&stroke, &path, 0.0);
        assert_eq!(result.len(), 3);
        near(result[0][1], point(-6.0, 0.0));
        near(result[1][0], point(-4.0, 0.0));
        near(result[1][1], point(4.0, 0.0));
        near(result[2][0], point(6.0, 0.0));
    }

    #[test]
    fn candidate_budget_is_shared_between_calls_and_reserved_before_clipping() {
        let stroke = [point(-10.0, 0.0), point(10.0, 0.0)];
        let path = [eraser(0.0, 0.0, 1.0)];
        let mut budget = EraseBudget::new(4, 2, 4);
        assert!(matches!(
            erase_polyline(&stroke, &path, 0.0, &mut budget),
            Ok(EraseOutcome::Fragments(_))
        ));
        assert_eq!(
            erase_polyline(&stroke, &path, 0.0, &mut budget),
            Err(EraseLimit::Checks)
        );

        let huge_stroke = vec![point(0.0, 0.0); 65_536];
        let huge_path = vec![eraser(0.0, 0.0, 1.0); 1024];
        assert_eq!(
            erase_polyline(
                &huge_stroke,
                &huge_path,
                0.0,
                &mut EraseBudget::new(100_000, 2, 4)
            ),
            Err(EraseLimit::Checks)
        );
    }

    #[test]
    fn output_budget_is_shared_and_does_not_charge_unchanged_strokes() {
        let stroke = [point(-10.0, 0.0), point(10.0, 0.0)];
        let hit = [eraser(0.0, 0.0, 1.0)];
        let miss = [eraser(0.0, 10.0, 1.0)];
        let mut budget = EraseBudget::new(100, 3, 8);
        assert_eq!(
            erase_polyline(&stroke, &miss, 0.0, &mut budget),
            Ok(EraseOutcome::Unchanged)
        );
        assert!(matches!(
            erase_polyline(&stroke, &hit, 0.0, &mut budget),
            Ok(EraseOutcome::Fragments(_))
        ));
        assert_eq!(
            erase_polyline(&stroke, &hit, 0.0, &mut budget),
            Err(EraseLimit::Fragments)
        );
        let mut budget = EraseBudget::new(100, 4, 7);
        assert!(matches!(
            erase_polyline(&stroke, &hit, 0.0, &mut budget),
            Ok(EraseOutcome::Fragments(_))
        ));
        assert_eq!(
            erase_polyline(&stroke, &hit, 0.0, &mut budget),
            Err(EraseLimit::Points)
        );
        assert_eq!(
            erase_polyline(
                &stroke,
                &[eraser(0.0, 0.0, 11.0)],
                0.0,
                &mut EraseBudget::new(100, 0, 0)
            ),
            Ok(EraseOutcome::Fragments(Vec::new()))
        );
    }

    #[test]
    fn narrow_eraser_clips_at_far_world_coordinates() {
        let stroke = [
            point(999_980.0, -1_000_000.0),
            point(1_000_000.0, -1_000_000.0),
        ];
        let path = [eraser(999_990.0, -1_000_000.0, 0.125)];
        let result = visible_fragments(&stroke, &path, 0.0);
        assert_eq!(result.len(), 2);
        near(result[0][1], point(999_989.875, -1_000_000.0));
        near(result[1][0], point(999_990.125, -1_000_000.0));
    }
}
