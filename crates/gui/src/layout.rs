//! Pure height state and drag math for the resizable main-panel regions.
//!
//! The GPUI layer keeps the three heights in [`AppState`](crate::AppState)
//! / [`AgentUi`](crate::agent::AgentUi) and calls [`apply_divider_drag`] on
//! every mouse move. Keeping the arithmetic here makes the clamping and
//! direction semantics unit-testable without a window.

/// Bounds for the Agent question box height, in pixels.
pub(crate) const AGENT_QUESTION_MIN: f32 = 64.0;
pub(crate) const AGENT_QUESTION_MAX: f32 = 320.0;

/// Bounds for the SQL editor textarea height, in pixels.
pub(crate) const SQL_EDITOR_MIN: f32 = 96.0;
pub(crate) const SQL_EDITOR_MAX: f32 = 480.0;

/// Bounds for the result table area height, in pixels.
pub(crate) const RESULTS_MIN: f32 = 160.0;
pub(crate) const RESULTS_MAX: f32 = 800.0;

/// Fixed height the Agent question box rendered at before it became
/// resizable.
const CURRENT_AGENT_QUESTION_HEIGHT: f32 = 64.0;

/// Fixed height the SQL editor textarea rendered at before it became
/// resizable (halved from 120px to 60px in the previous layout). It is
/// below the new 96px minimum, so the initial height is clamped up to it.
const CURRENT_SQL_EDITOR_HEIGHT: f32 = 60.0;

/// Baseline for the result area. Its rendered height is normally the flex
/// remainder of the main column; this is only the starting value before the
/// first measured frame.
const INITIAL_RESULTS_HEIGHT: f32 = 360.0;

/// The divider between two vertically adjacent main-panel regions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Divider {
    /// Between the Agent question box and the SQL editor (also shrinks or
    /// grows the SQL editor, keeping the results area untouched).
    AgentSql,
    /// Between the SQL editor and the results area (the results area's flex
    /// height absorbs the opposite delta).
    SqlResults,
}

/// The three draggable region heights, all in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PanelHeights {
    pub(crate) agent_question: f32,
    pub(crate) sql_editor: f32,
    pub(crate) results: f32,
}

/// The heights the regions start at: the old fixed heights, clamped into
/// the new allowed ranges.
pub(crate) fn initial_heights() -> PanelHeights {
    PanelHeights {
        agent_question: clamp_height(
            CURRENT_AGENT_QUESTION_HEIGHT,
            0.0,
            AGENT_QUESTION_MIN,
            AGENT_QUESTION_MAX,
        ),
        sql_editor: clamp_height(
            CURRENT_SQL_EDITOR_HEIGHT,
            0.0,
            SQL_EDITOR_MIN,
            SQL_EDITOR_MAX,
        ),
        results: clamp_height(INITIAL_RESULTS_HEIGHT, 0.0, RESULTS_MIN, RESULTS_MAX),
    }
}

/// Applies a pixel delta to `current` and clamps the result into
/// `[min, max]`. A positive delta grows the region.
pub(crate) fn clamp_height(current: f32, delta: f32, min: f32, max: f32) -> f32 {
    (current + delta).clamp(min, max)
}

/// Applies a vertical mouse delta (`delta_y > 0` means dragging downward)
/// to the two regions adjacent to `divider`.
///
/// Dragging down moves the divider down: the region above the divider grows
/// by the delta and the one below shrinks by the same amount. Dragging up
/// reverses that. When either neighbour reaches its min or max, the
/// effective delta is truncated so the pair's combined height stays
/// constant and the divider stops at the boundary.
pub(crate) fn apply_divider_drag(
    heights: PanelHeights,
    divider: Divider,
    delta_y: f32,
) -> PanelHeights {
    if !delta_y.is_finite() {
        return heights;
    }
    match divider {
        Divider::AgentSql => {
            let (agent_question, sql_editor) = drag_pair(
                heights.agent_question,
                heights.sql_editor,
                delta_y,
                AGENT_QUESTION_MIN,
                AGENT_QUESTION_MAX,
                SQL_EDITOR_MIN,
                SQL_EDITOR_MAX,
            );
            PanelHeights {
                agent_question,
                sql_editor,
                results: heights.results,
            }
        }
        Divider::SqlResults => {
            let (sql_editor, results) = drag_pair(
                heights.sql_editor,
                heights.results,
                delta_y,
                SQL_EDITOR_MIN,
                SQL_EDITOR_MAX,
                RESULTS_MIN,
                RESULTS_MAX,
            );
            PanelHeights {
                agent_question: heights.agent_question,
                sql_editor,
                results,
            }
        }
    }
}

/// Moves a divider between an upper and a lower region, preserving their
/// combined height and stopping as soon as either neighbour is at a bound.
fn drag_pair(
    upper: f32,
    lower: f32,
    delta_y: f32,
    upper_min: f32,
    upper_max: f32,
    lower_min: f32,
    lower_max: f32,
) -> (f32, f32) {
    let upper = clamp_height(upper, 0.0, upper_min, upper_max);
    let lower = clamp_height(lower, 0.0, lower_min, lower_max);
    // Positive delta grows the upper region (bounded by its own max and the
    // lower region's min); negative delta shrinks it (bounded by its own min
    // and the lower region's max).
    let max_grow = (upper_max - upper).min(lower - lower_min);
    let max_shrink = (upper - upper_min).min(lower_max - lower);
    let effective = delta_y.clamp(-max_shrink, max_grow);
    (upper + effective, lower - effective)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heights(agent_question: f32, sql_editor: f32, results: f32) -> PanelHeights {
        PanelHeights {
            agent_question,
            sql_editor,
            results,
        }
    }

    #[test]
    fn clamp_height_applies_delta_and_clamps_to_range() {
        assert_eq!(clamp_height(100.0, 10.0, 64.0, 320.0), 110.0);
        assert_eq!(clamp_height(100.0, -10.0, 64.0, 320.0), 90.0);
        // Overshooting the max/min stops at the bound.
        assert_eq!(clamp_height(310.0, 100.0, 64.0, 320.0), 320.0);
        assert_eq!(clamp_height(70.0, -100.0, 64.0, 320.0), 64.0);
        // A zero delta still clamps an out-of-range value.
        assert_eq!(clamp_height(500.0, 0.0, 64.0, 320.0), 320.0);
    }

    #[test]
    fn dragging_down_grows_the_region_above_and_shrinks_the_region_below() {
        let base = heights(100.0, 200.0, 400.0);

        assert_eq!(
            apply_divider_drag(base, Divider::AgentSql, 20.0),
            heights(120.0, 180.0, 400.0)
        );
        assert_eq!(
            apply_divider_drag(base, Divider::AgentSql, -20.0),
            heights(80.0, 220.0, 400.0)
        );

        assert_eq!(
            apply_divider_drag(base, Divider::SqlResults, 30.0),
            heights(100.0, 230.0, 370.0)
        );
        assert_eq!(
            apply_divider_drag(base, Divider::SqlResults, -30.0),
            heights(100.0, 170.0, 430.0)
        );

        // The pair the divider separates keeps its combined height.
        let moved = apply_divider_drag(base, Divider::AgentSql, 20.0);
        assert_eq!(
            moved.agent_question + moved.sql_editor,
            base.agent_question + base.sql_editor
        );
        let moved = apply_divider_drag(base, Divider::SqlResults, 30.0);
        assert_eq!(
            moved.sql_editor + moved.results,
            base.sql_editor + base.results
        );
    }

    #[test]
    fn a_drag_stops_when_either_neighbour_reaches_its_min_or_max() {
        // Ask box reaches max after 10px; the divider stops there even
        // though SQL still has room to shrink.
        let base = heights(310.0, 200.0, 400.0);
        assert_eq!(
            apply_divider_drag(base, Divider::AgentSql, 50.0),
            heights(AGENT_QUESTION_MAX, 190.0, 400.0)
        );

        // SQL at its minimum blocks dragging the ask|sql divider down.
        let base = heights(100.0, SQL_EDITOR_MIN, 400.0);
        assert_eq!(apply_divider_drag(base, Divider::AgentSql, 50.0), base);

        // Ask box at its minimum blocks dragging the ask|sql divider up.
        let base = heights(AGENT_QUESTION_MIN, 200.0, 400.0);
        assert_eq!(apply_divider_drag(base, Divider::AgentSql, -50.0), base);

        // Results at its minimum blocks dragging the sql|results divider
        // down.
        let base = heights(100.0, 300.0, RESULTS_MIN);
        assert_eq!(apply_divider_drag(base, Divider::SqlResults, 50.0), base);

        // Results at its maximum blocks dragging the sql|results divider up.
        let base = heights(100.0, 300.0, RESULTS_MAX);
        assert_eq!(apply_divider_drag(base, Divider::SqlResults, -50.0), base);

        // SQL at its max caps growth, and results still only shrinks by the
        // effective delta.
        let base = heights(100.0, 470.0, 400.0);
        assert_eq!(
            apply_divider_drag(base, Divider::SqlResults, 50.0),
            heights(100.0, SQL_EDITOR_MAX, 390.0)
        );

        // Results max caps growth when dragging up; SQL still shrinks by the
        // effective delta.
        let base = heights(100.0, 300.0, 790.0);
        assert_eq!(
            apply_divider_drag(base, Divider::SqlResults, -50.0),
            heights(100.0, 290.0, RESULTS_MAX)
        );
    }

    #[test]
    fn initial_heights_come_from_the_old_fixed_heights_within_the_new_ranges() {
        let initial = initial_heights();
        assert_eq!(initial.agent_question, AGENT_QUESTION_MIN);
        // The old 60px editor is clamped up to the new 96px minimum.
        assert_eq!(initial.sql_editor, SQL_EDITOR_MIN);
        assert_eq!(initial.results, INITIAL_RESULTS_HEIGHT);
        assert!((AGENT_QUESTION_MIN..=AGENT_QUESTION_MAX).contains(&initial.agent_question));
        assert!((SQL_EDITOR_MIN..=SQL_EDITOR_MAX).contains(&initial.sql_editor));
        assert!((RESULTS_MIN..=RESULTS_MAX).contains(&initial.results));
    }
}
