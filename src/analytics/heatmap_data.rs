use chrono::{Datelike, Duration, NaiveDate, Weekday};

use crate::db::models::UsageEvent;
use crate::utils::time::TimeRange;

#[derive(Clone, Debug)]
pub struct HeatmapCell {
    pub intensity: u8,
    pub is_future: bool,
    pub is_padding: bool,
}

#[derive(Clone, Debug)]
pub struct HeatmapData {
    pub weeks: Vec<Vec<HeatmapCell>>,
    pub month_labels: Vec<(usize, String)>,
}

/// How many levels the heatmap has: no usage, then four shades of activity.
pub const HEAT_LEVELS: usize = 5;

/// Builds the contribution grid for the selected range, padded out to whole Monday–Sunday
/// weeks. "All time" shows the current calendar year (`Jan 1` through `Dec 31` of
/// `today`'s year) so month columns run cleanly from `Jan` to `Dec`.
pub fn build_heatmap_data(
    events: &[&UsageEvent],
    range: TimeRange,
    today: NaiveDate,
) -> HeatmapData {
    let year = today.year();
    let (window_start, window_end, is_calendar_year) = match range.start_date(today) {
        Some(start) => (start, today, false),
        None => (
            NaiveDate::from_ymd_opt(year, 1, 1).expect("Jan 1 is always valid"),
            NaiveDate::from_ymd_opt(year, 12, 31).expect("Dec 31 is always valid"),
            true,
        ),
    };
    let data_end = today;
    let grid_start =
        window_start - Duration::days(window_start.weekday().num_days_from_monday() as i64);
    let grid_end =
        window_end + Duration::days((6 - window_end.weekday().num_days_from_monday()) as i64);

    let mut totals = std::collections::BTreeMap::<NaiveDate, u64>::new();
    for event in events {
        let Some(date) = event.activity_date() else {
            continue;
        };
        if date < window_start || date > data_end {
            continue;
        }
        let total = totals.entry(date).or_default();
        *total = total.saturating_add(event.tokens.total());
    }

    let thresholds = intensity_thresholds(totals.values().copied().filter(|total| *total > 0));
    let mut date = grid_start;
    let mut weeks = Vec::new();
    let mut month_labels = Vec::new();
    let mut last_labelled_ym: Option<(i32, u32)> = None;
    let mut week_index = 0usize;
    while date <= grid_end {
        let mut week = Vec::with_capacity(7);
        let mut label_for_week: Option<(i32, u32, String)> = None;
        for _ in 0..7 {
            let in_window = date >= window_start && date <= window_end;
            let label_eligible = if is_calendar_year {
                in_window
            } else {
                date <= data_end
            };
            if label_for_week.is_none() && label_eligible && date.day() == 1 {
                label_for_week = Some((date.year(), date.month(), date.format("%b").to_string()));
            }
            let tokens = totals.get(&date).copied().unwrap_or_default();
            let intensity = map_intensity(tokens, &thresholds);
            let is_future = date > data_end;
            // In calendar-year mode only out-of-year padding days are blank; in-year future
            // days stay visible as empty dots so the full Jan–Dec grid keeps its shape.
            let is_padding = if is_calendar_year {
                !in_window
            } else {
                is_future
            };
            week.push(HeatmapCell {
                intensity,
                is_future,
                is_padding,
            });
            date += Duration::days(1);
        }
        if let Some((y, m, label)) = label_for_week {
            month_labels.push((week_index, label));
            last_labelled_ym = Some((y, m));
        }
        weeks.push(week);
        week_index += 1;
    }

    if !is_calendar_year
        && let Some(last_week_index) = weeks.len().checked_sub(1)
        && last_labelled_ym != Some((data_end.year(), data_end.month()))
    {
        month_labels.push((last_week_index, data_end.format("%b").to_string()));
    }

    HeatmapData {
        weeks,
        month_labels,
    }
}

/// The edges between the levels, as the quintiles of the window's active days by nearest
/// rank. Deriving the bucket edges from the distribution, rather than from the busiest
/// day, stops one outlier from pushing every other day into the lowest bucket.
fn intensity_thresholds(active: impl Iterator<Item = u64>) -> [u64; HEAT_LEVELS - 2] {
    let mut values = active.collect::<Vec<_>>();
    values.sort_unstable();

    if values.is_empty() {
        return [0; HEAT_LEVELS - 2];
    }

    let at = |numerator: usize, denominator: usize| {
        let rank = (values.len() * numerator).div_ceil(denominator).max(1);
        values[rank - 1]
    };

    // One edge fewer than the buckets: three edges make four buckets, one per quartile
    // of the active days.
    let buckets = HEAT_LEVELS - 1;
    let mut edges = [0u64; HEAT_LEVELS - 2];
    for (index, edge) in edges.iter_mut().enumerate() {
        *edge = at(index + 1, buckets);
    }
    edges
}

/// Level 0 is a day with no usage at all, which is absence rather than low activity, so it
/// takes no part in the distribution. A token count equal to a threshold takes the lower
/// bucket, so two days with the same total never get different shades.
fn map_intensity(tokens: u64, thresholds: &[u64; HEAT_LEVELS - 2]) -> u8 {
    if tokens == 0 {
        return 0;
    }

    for (index, edge) in thresholds.iter().enumerate() {
        if tokens <= *edge {
            return (index + 1) as u8;
        }
    }

    (HEAT_LEVELS - 1) as u8
}

pub fn weekday_labels() -> [Weekday; 7] {
    [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
        Weekday::Sat,
        Weekday::Sun,
    ]
}

#[cfg(test)]
mod tests {
    use super::{HEAT_LEVELS, build_heatmap_data, intensity_thresholds, map_intensity};
    use crate::db::models::{TokenUsage, UsageEvent};
    use crate::utils::time::TimeRange;
    use chrono::{Datelike, Duration, Local, NaiveDate};

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 10, 17).unwrap()
    }

    fn event_days_ago(days: i64, tokens: u64) -> UsageEvent {
        let date = today() - chrono::Duration::days(days);
        let created_at = date
            .and_hms_opt(9, 0, 0)
            .unwrap()
            .and_local_timezone(Local)
            .single()
            .unwrap();

        UsageEvent {
            session_id: "ses_1".to_string(),
            parent_session_id: None,
            session_title: None,
            session_started_at: Some(created_at),
            session_archived_at: None,
            project_name: None,
            project_path: None,
            provider_id: None,
            model_id: "gpt-5".to_string(),
            agent: None,
            finish_reason: None,
            tokens: TokenUsage {
                input: tokens,
                output: 0,
                cache_read: 0,
                cache_write: 0,
            },
            created_at: Some(created_at),
            completed_at: Some(created_at),
            stored_cost_usd: None,
        }
    }

    fn level_counts(data: &super::HeatmapData) -> [usize; HEAT_LEVELS] {
        let mut counts = [0usize; HEAT_LEVELS];
        for week in &data.weeks {
            for cell in week {
                counts[cell.intensity as usize] += 1;
            }
        }
        counts
    }

    fn thresholds(values: &[u64]) -> [u64; HEAT_LEVELS - 2] {
        intensity_thresholds(values.iter().copied())
    }

    fn levels(values: &[u64]) -> [usize; HEAT_LEVELS] {
        let edges = thresholds(values);
        let mut counts = [0usize; HEAT_LEVELS];
        for tokens in values {
            counts[map_intensity(*tokens, &edges) as usize] += 1;
        }
        counts
    }

    #[test]
    fn month_labels_sit_over_weeks_containing_each_months_first() {
        // Every month label in a calendar year sits over the week containing that
        // month's 1st, so every day of the month falls on or after its own label and
        // Jan always opens column 0.
        let today = NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
        let data = build_heatmap_data(&[], TimeRange::All, today);

        assert_eq!(data.month_labels.len(), 12);
        assert_eq!(data.month_labels[0], (0, "Jan".to_string()));
        let mut previous = 0usize;
        let mut first = true;
        for (week, _) in &data.month_labels {
            assert!(*week < data.weeks.len());
            if !first {
                let gap = *week - previous;
                assert!(
                    gap == 4 || gap == 5,
                    "labels stay four or five columns apart, got {week} after {previous}"
                );
            }
            first = false;
            previous = *week;
        }

        let grid_start = {
            let jan_1 = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
            jan_1 - Duration::days(jan_1.weekday().num_days_from_monday() as i64)
        };
        for (week, label) in &data.month_labels {
            let monday = grid_start + Duration::days(*week as i64 * 7);
            let has_first = (0..7).any(|offset| {
                let day = monday + Duration::days(offset);
                day.year() == 2026 && day.day() == 1 && day.format("%b").to_string() == *label
            });
            assert!(
                has_first,
                "{label} at week {week} must contain the 1st of {label} 2026"
            );
        }
    }

    #[test]
    fn month_labels_run_chronologically_without_gaps() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
        let data = build_heatmap_data(&[], TimeRange::All, today);

        for (index, (_, label)) in data.month_labels.iter().enumerate() {
            let expected = NaiveDate::from_ymd_opt(2026, index as u32 + 1, 1)
                .unwrap()
                .format("%b")
                .to_string();
            assert_eq!(label, &expected, "labels must run Jan..Dec");
        }
        assert_eq!(data.month_labels.len(), 12);
    }

    #[test]
    fn calendar_year_labels_december_over_the_first_week_with_december_days() {
        // On 2026-12-01..2026-12-06, Dec 1 (Tue) falls in week 48 (Nov 30..Dec 6).
        // Dec must sit at week 48, never leaving shaded December days unlabelled.
        for day in [1u32, 4, 6] {
            let today = NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
            let event_time = today
                .and_hms_opt(10, 0, 0)
                .unwrap()
                .and_local_timezone(Local)
                .single()
                .unwrap();
            let mut event = event_days_ago(0, 5_000);
            event.created_at = Some(event_time);
            event.session_started_at = Some(event_time);

            let data = build_heatmap_data(&[&event], TimeRange::All, today);

            assert_eq!(data.weeks.len(), 53);
            assert_eq!(data.month_labels.first(), Some(&(0, "Jan".to_string())));
            assert_eq!(data.month_labels.last(), Some(&(48, "Dec".to_string())));
            assert_eq!(data.weeks[48][day as usize].intensity, 1);
            assert!(!data.weeks[48][day as usize].is_future);
            assert!(!data.weeks[48][day as usize].is_padding);

            // Out-of-year padding: Mon-Wed of week 0 (Dec 29-31, 2025) and Fri-Sun of
            // week 52 (Jan 1-3, 2027) are blank padding; Dec 2-31 remain in-year cells.
            assert!(data.weeks[0][0].is_padding);
            assert!(data.weeks[0][2].is_padding);
            assert!(!data.weeks[0][3].is_padding);
            assert!(!data.weeks[52][3].is_padding);
            assert!(data.weeks[52][4].is_padding);
            if day < 6 {
                assert!(data.weeks[48][6].is_future);
                assert!(!data.weeks[48][6].is_padding);
            }
        }
    }

    #[test]
    fn calendar_year_excludes_prior_year_usage_and_handles_leap_years() {
        let prior_year = NaiveDate::from_ymd_opt(2025, 12, 20)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap()
            .and_local_timezone(Local)
            .single()
            .unwrap();
        let mut old_event = event_days_ago(0, 10_000);
        old_event.created_at = Some(prior_year);
        old_event.session_started_at = Some(prior_year);

        let data_2026 = build_heatmap_data(
            &[&old_event],
            TimeRange::All,
            NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
        );
        assert_eq!(level_counts(&data_2026)[1..], [0, 0, 0, 0]);
        assert_eq!(data_2026.month_labels.len(), 12);

        // Leap year starting Monday (2024: 53 weeks) and Sunday (2040: 54 weeks).
        let data_2024 = build_heatmap_data(
            &[],
            TimeRange::All,
            NaiveDate::from_ymd_opt(2024, 6, 1).unwrap(),
        );
        assert_eq!(data_2024.weeks.len(), 53);
        assert_eq!(data_2024.month_labels.len(), 12);

        let data_2040 = build_heatmap_data(
            &[],
            TimeRange::All,
            NaiveDate::from_ymd_opt(2040, 6, 1).unwrap(),
        );
        assert_eq!(data_2040.weeks.len(), 54);
        assert_eq!(data_2040.month_labels.len(), 12);
        assert_eq!(
            data_2040.month_labels.first(),
            Some(&(0, "Jan".to_string()))
        );
        assert_eq!(
            data_2040.month_labels.last(),
            Some(&(48, "Dec".to_string()))
        );
    }

    #[test]
    fn thresholds_are_the_nearest_rank_quartiles() {
        let series = (1..=100u64).collect::<Vec<_>>();
        assert_eq!(thresholds(&series), [25, 50, 75]);
    }

    #[test]
    fn maps_levels_from_the_thresholds() {
        let edges = [10, 30, 70];

        assert_eq!(map_intensity(0, &edges), 0);
        assert_eq!(map_intensity(5, &edges), 1);
        assert_eq!(map_intensity(10, &edges), 1);
        assert_eq!(map_intensity(11, &edges), 2);
        assert_eq!(map_intensity(30, &edges), 2);
        assert_eq!(map_intensity(50, &edges), 3);
        assert_eq!(map_intensity(70, &edges), 3);
        assert_eq!(map_intensity(71, &edges), 4);
    }

    #[test]
    fn tied_days_share_a_bucket() {
        assert_eq!(thresholds(&[7, 7, 7, 7]), [7, 7, 7]);
        assert_eq!(map_intensity(7, &[7, 7, 7]), 1);
    }

    #[test]
    fn sparse_windows_are_handled() {
        assert_eq!(thresholds(&[]), [0, 0, 0]);
        assert_eq!(thresholds(&[5]), [5, 5, 5]);
        assert_eq!(thresholds(&[5, 9]), [5, 5, 9]);

        assert_eq!(map_intensity(5, &[5, 5, 5]), 1);
        assert_eq!(map_intensity(9, &[5, 5, 9]), 3);
    }

    #[test]
    fn one_outlier_day_does_not_flatten_the_map() {
        // The shape that collapsed the old even-interval buckets: one enormous day and a
        // long tail below a quarter of it.
        let mut series = (1..=50u64).map(|day| day * 1_000_000).collect::<Vec<_>>();
        series.push(1_000_000_000);

        let counts = levels(&series);

        for level in 1..HEAT_LEVELS {
            assert!(
                counts[level] > 0,
                "every level must be used, got {counts:?}"
            );
        }
        assert!(
            counts[1] <= series.len() / 4 + 1,
            "the lowest level must not hold most active days, got {counts:?}"
        );
    }

    #[test]
    fn all_time_keeps_the_year_at_a_glance_window() {
        let events = [event_days_ago(0, 10)];
        let borrowed = events.iter().collect::<Vec<_>>();

        let data = build_heatmap_data(&borrowed, TimeRange::All, today());

        assert_eq!(data.weeks.len(), 53, "all time covers a padded year");
        assert_eq!(data.weeks[0].len(), 7);
        assert!(data.month_labels.iter().all(|(week, _)| *week < 53));
    }

    #[test]
    fn a_range_shrinks_the_grid_to_that_range() {
        let events = (0..40)
            .map(|days| event_days_ago(days, 1_000))
            .collect::<Vec<_>>();
        let borrowed = events.iter().collect::<Vec<_>>();

        let week = build_heatmap_data(&borrowed, TimeRange::Last7Days, today());
        let month = build_heatmap_data(&borrowed, TimeRange::Last30Days, today());

        assert_eq!(week.weeks.len(), 2, "seven days plus padding");
        assert_eq!(month.weeks.len(), 5, "thirty days plus padding");
        assert!(week.month_labels.iter().all(|(index, _)| *index < 2));
        assert!(month.month_labels.iter().all(|(index, _)| *index < 5));
    }

    #[test]
    fn a_range_ignores_usage_outside_it() {
        // The huge day is well outside the week, so it can neither colour a cell nor set
        // the bucket edges for the days that are inside.
        let events = [
            event_days_ago(0, 1_000),
            event_days_ago(3, 2_000),
            event_days_ago(40, 5_000_000_000),
        ];
        let borrowed = events.iter().collect::<Vec<_>>();

        let data = build_heatmap_data(&borrowed, TimeRange::Last7Days, today());
        let counts = level_counts(&data);

        assert_eq!(counts.iter().sum::<usize>(), 14, "two padded weeks");
        assert_eq!(
            counts[0], 12,
            "only the two days inside the range have usage, got {counts:?}"
        );
    }

    #[test]
    fn a_short_range_still_uses_every_level() {
        let events = (0..7)
            .map(|days| event_days_ago(days, (7 - days) as u64 * 1_000_000))
            .collect::<Vec<_>>();
        let borrowed = events.iter().collect::<Vec<_>>();

        let counts = level_counts(&build_heatmap_data(
            &borrowed,
            TimeRange::Last7Days,
            today(),
        ));

        for level in 1..HEAT_LEVELS {
            assert!(
                counts[level] > 0,
                "a week of usage must still spread across the levels, got {counts:?}"
            );
        }
    }

    #[test]
    fn today_covers_a_single_day() {
        let events = [event_days_ago(0, 1_000), event_days_ago(1, 5_000_000_000)];
        let borrowed = events.iter().collect::<Vec<_>>();

        let data = build_heatmap_data(&borrowed, TimeRange::Today, today());
        let counts = level_counts(&data);

        assert_eq!(data.weeks.len(), 1, "one day plus padding is a single week");
        assert_eq!(counts.iter().sum::<usize>(), 7);
        assert_eq!(counts[0], 6, "only today has usage, got {counts:?}");
    }

    #[test]
    fn an_empty_range_renders_as_empty() {
        let data = build_heatmap_data(&[], TimeRange::Last7Days, today());

        assert_eq!(level_counts(&data), [14, 0, 0, 0, 0]);
        assert_eq!(
            data.month_labels.last().map(|(_, l)| l.as_str()),
            Some("Oct")
        );
    }
}
