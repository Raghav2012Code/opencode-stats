use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::analytics::heatmap_data::{HEAT_LEVELS, HeatmapData, weekday_labels};
use crate::ui::theme::Theme;

/// One glyph per level, from no usage to the busiest day. The ink grows with the level,
/// so the ramp still reads when the colours are close together.
/// Every glyph fills its whole cell, so neighbouring cells join into one solid block.
const LEVEL_GLYPHS: [char; HEAT_LEVELS] = ['·', '░', '▒', '▓', '█'];

pub struct HeatmapWidget<'a> {
    pub data: &'a HeatmapData,
    pub theme: &'a Theme,
}

const ROW_LABEL_WIDTH: usize = 4;

impl Widget for HeatmapWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let mut lines = Vec::new();

        // A narrow panel keeps the week containing today and fills the window backwards with
        // recent past; only leftover columns go to future weeks. In the rolling ranges today
        // is the last week, so this leaves their window unchanged.
        let shown_weeks = (area.width as usize).saturating_sub(ROW_LABEL_WIDTH);
        let today_week = self
            .data
            .weeks
            .iter()
            .rposition(|week| week.iter().any(|cell| !cell.is_future));
        let skip = if shown_weeks >= self.data.weeks.len() {
            0
        } else {
            match today_week {
                Some(today_week) => (today_week + 1).saturating_sub(shown_weeks),
                None => self.data.weeks.len().saturating_sub(shown_weeks),
            }
        };

        lines.push(Line::styled(
            build_month_header(self.data, area.width as usize, skip, skip + shown_weeks),
            self.theme.muted_style(),
        ));

        for (row_index, weekday) in weekday_labels().iter().enumerate() {
            let name = weekday_label(row_index, weekday);
            let mut spans = vec![Span::styled(name, self.theme.muted_style())];
            for week in self.data.weeks.iter().skip(skip).take(shown_weeks) {
                let cell = &week[row_index];
                let (symbol, style) = if cell.is_padding {
                    (' ', Style::default())
                } else {
                    let level = (cell.intensity as usize).min(HEAT_LEVELS - 1);
                    (
                        LEVEL_GLYPHS[level],
                        Style::default().fg(self.theme.heat_level(level as u8)),
                    )
                };
                spans.push(Span::styled(symbol.to_string(), style));
            }
            lines.push(Line::from(spans));
        }

        Paragraph::new(lines).render(area, buf);
    }
}

pub fn heatmap_legend_line(theme: &Theme) -> Line<'static> {
    let mut spans = vec![Span::styled("    Less ", theme.muted_style())];
    for (index, glyph) in LEVEL_GLYPHS.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(
            glyph.to_string(),
            Style::default().fg(theme.heat_level(index as u8)),
        ));
    }
    spans.push(Span::styled(" More", theme.muted_style()));

    Line::from(spans)
}

/// The month names over the drawn weeks. Only weeks in `skip..end` are drawn, so labels
/// belonging to weeks outside that window are dropped too. The layout runs from the
/// newest drawn month backwards: the right edge is what a glance wants, so when the panel
/// is too narrow the newest label keeps its place and the ones before it slide left,
/// never cut.
fn build_month_header(data: &HeatmapData, max_width: usize, skip: usize, end: usize) -> String {
    let mut header = vec![' '; max_width];
    let mut placed = Vec::new();
    let mut limit = max_width;

    for (week_index, label) in data.month_labels.iter().rev() {
        if *week_index >= end {
            continue;
        }
        let Some(drawn_index) = week_index.checked_sub(skip) else {
            continue;
        };
        let label_width = label.chars().count();
        let start = (ROW_LABEL_WIDTH + drawn_index).min(limit.saturating_sub(label_width));
        if start < ROW_LABEL_WIDTH {
            break;
        }
        placed.push((start, label));
        // One blank column between neighbours.
        limit = start.saturating_sub(1);
    }

    for (start, label) in placed.into_iter().rev() {
        for (offset, ch) in label.chars().enumerate() {
            header[start + offset] = ch;
        }
    }

    header.into_iter().collect()
}

fn weekday_label(row_index: usize, weekday: &chrono::Weekday) -> String {
    match row_index {
        0 | 2 | 4 | 6 => format!(
            "{:>3} ",
            format!("{:?}", weekday).chars().take(3).collect::<String>()
        ),
        _ => " ".repeat(ROW_LABEL_WIDTH),
    }
}

#[cfg(test)]
mod tests {
    use super::{HeatmapWidget, ROW_LABEL_WIDTH};
    use crate::analytics::heatmap_data::{HEAT_LEVELS, HeatmapCell, HeatmapData};
    use crate::db::models::{TokenUsage, UsageEvent};
    use crate::ui::theme::Theme;
    use crate::utils::time::TimeRange;
    use chrono::{Datelike, Local, NaiveDate};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::style::Color;
    use ratatui::widgets::Paragraph;

    /// One column per level, so every level appears in the rendered grid.
    fn data_with_every_level() -> HeatmapData {
        let weeks = (0..HEAT_LEVELS as u8)
            .map(|level| {
                (0..7)
                    .map(|_| HeatmapCell {
                        intensity: level,
                        is_future: false,
                        is_padding: false,
                    })
                    .collect()
            })
            .collect();

        HeatmapData {
            weeks,
            month_labels: Vec::new(),
        }
    }

    fn distinct(colors: Vec<Color>) -> Vec<Color> {
        let mut seen = Vec::new();
        for color in colors {
            if !seen.contains(&color) {
                seen.push(color);
            }
        }
        seen
    }

    /// Renders the grid and the legend, and returns the colours of each.
    fn rendered_heat_colours(theme: &Theme) -> (Vec<Color>, Vec<Color>) {
        let data = data_with_every_level();
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    HeatmapWidget { data: &data, theme },
                    Rect::new(0, 0, 40, 10),
                );
                frame.render_widget(
                    Paragraph::new(super::heatmap_legend_line(theme)),
                    Rect::new(0, 9, 40, 1),
                );
            })
            .unwrap();

        let buffer = terminal.backend().buffer();
        let mut grid = Vec::new();
        let mut legend = Vec::new();

        for y in 1..8u16 {
            for x in ROW_LABEL_WIDTH as u16..(ROW_LABEL_WIDTH + HEAT_LEVELS) as u16 {
                if let Some(cell) = buffer.cell((x, y)) {
                    grid.push(cell.fg);
                }
            }
        }
        for x in 0..40u16 {
            if let Some(cell) = buffer.cell((x, 9))
                && matches!(cell.symbol(), "·" | "░" | "▒" | "▓" | "█")
            {
                legend.push(cell.fg);
            }
        }

        (distinct(grid), distinct(legend))
    }

    fn header_row(data: &HeatmapData, theme: &Theme, width: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(HeatmapWidget { data, theme }, Rect::new(0, 0, width, 10));
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.width)
            .map(|x| buffer.cell((x, 0)).map(|cell| cell.symbol()).unwrap_or(" "))
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    fn event_on(date: NaiveDate, tokens: u64) -> UsageEvent {
        let created_at = date
            .and_hms_opt(10, 0, 0)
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

    /// The rendered rows, header first, then one row per weekday.
    fn rendered_rows(data: &HeatmapData, width: u16) -> Vec<String> {
        let theme = Theme::builtin_dark();
        let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    HeatmapWidget {
                        data,
                        theme: &theme,
                    },
                    Rect::new(0, 0, width, 10),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| {
                        buffer
                            .cell((x, y))
                            .map(|cell| cell.symbol().to_string())
                            .unwrap_or_default()
                    })
                    .collect::<String>()
            })
            .collect()
    }

    fn full_year_labels() -> HeatmapData {
        let weeks = (0..53)
            .map(|_| {
                (0..7)
                    .map(|_| HeatmapCell {
                        intensity: 1,
                        is_future: false,
                        is_padding: false,
                    })
                    .collect()
            })
            .collect();
        // The real layout for a year ending 20 Oct 2026: twelve labels, unevenly spaced.
        let months = [
            (2, "Nov"),
            (6, "Dec"),
            (11, "Jan"),
            (15, "Feb"),
            (19, "Mar"),
            (24, "Apr"),
            (28, "May"),
            (32, "Jun"),
            (37, "Jul"),
            (41, "Aug"),
            (46, "Sep"),
            (50, "Oct"),
        ];
        HeatmapData {
            weeks,
            month_labels: months
                .into_iter()
                .map(|(week, label)| (week, label.to_string()))
                .collect(),
        }
    }

    #[test]
    fn the_month_header_shows_every_label_whole_at_full_width() {
        let theme = Theme::builtin_dark();
        let row = header_row(&full_year_labels(), &theme, 70);

        for label in [
            "Nov", "Dec", "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct",
        ] {
            assert!(row.contains(label), "missing {label} in {row:?}");
        }
    }

    #[test]
    fn a_narrow_header_drops_labels_whole_instead_of_cutting_them() {
        let theme = Theme::builtin_dark();
        let data = full_year_labels();
        let row = header_row(&data, &theme, 50);

        assert!(row.contains("Aug"), "{row:?}");
        assert!(
            !row.contains('S') || row.contains("Sep"),
            "no cut-off label: {row:?}"
        );
        for label in [
            "Nov", "Dec", "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct",
        ] {
            let count = row.matches(label).count();
            assert!(count <= 1, "{label} appears cut or doubled: {row:?}");
            if count == 1 {
                let at = row.find(label).unwrap();
                assert!(
                    at + label.len() <= 50,
                    "{label} runs past the visible width: {row:?}"
                );
            }
        }
    }
    #[test]
    fn the_newest_month_slides_left_instead_of_disappearing() {
        // On 2026-11-03 the last label is Nov 2026, on the final of 53 columns. It
        // cannot start there, but the current month must not vanish from the header.
        let theme = Theme::builtin_dark();
        let weeks = (0..53)
            .map(|_| {
                (0..7)
                    .map(|_| HeatmapCell {
                        intensity: 0,
                        is_future: false,
                        is_padding: false,
                    })
                    .collect()
            })
            .collect();
        let data = HeatmapData {
            weeks,
            month_labels: vec![(48, "Oct".to_string()), (52, "Nov".to_string())],
        };

        // A panel wider than the 57-column grid keeps the true column (4 + 52).
        let wide = header_row(&data, &theme, 80);
        assert_eq!(wide.find("Nov"), Some(56), "{wide:?}");

        // At the grid's own width the label moves left just enough to fit whole.
        let tight = header_row(&data, &theme, 57);
        assert_eq!(tight.find("Nov"), Some(54), "{tight:?}");
        assert!(tight.ends_with("Nov"), "{tight:?}");
    }

    #[test]
    fn the_newest_month_fits_beside_a_label_one_column_away() {
        // On 2026-11-09 the newest label lands one column earlier than on the 3rd,
        // right against the label before it. That neighbour must give way by one
        // column; the newest month must not vanish instead.
        let theme = Theme::builtin_dark();
        let mut data = full_year_labels();
        data.month_labels = vec![(47, "Oct".to_string()), (51, "Nov".to_string())];

        let wide = header_row(&data, &theme, 80);
        assert_eq!(wide.find("Nov"), Some(55), "{wide:?}");
        assert_eq!(wide.find("Oct"), Some(51), "{wide:?}");

        let tight = header_row(&data, &theme, 57);
        assert_eq!(tight.find("Nov"), Some(54), "{tight:?}");
        assert_eq!(tight.find("Oct"), Some(50), "{tight:?}");
        assert!(tight.ends_with("Nov"), "{tight:?}");
    }

    #[test]
    fn a_full_year_keeps_both_novembers_at_grid_width() {
        // The rolling year that started this: Nov 2025 at the left edge and Nov 2026
        // on the final column. Both ends must stay labelled.
        let theme = Theme::builtin_dark();
        let mut data = full_year_labels();
        data.month_labels = vec![
            (0, "Nov".to_string()),
            (4, "Dec".to_string()),
            (9, "Jan".to_string()),
            (13, "Feb".to_string()),
            (17, "Mar".to_string()),
            (22, "Apr".to_string()),
            (26, "May".to_string()),
            (30, "Jun".to_string()),
            (35, "Jul".to_string()),
            (39, "Aug".to_string()),
            (44, "Sep".to_string()),
            (48, "Oct".to_string()),
            (52, "Nov".to_string()),
        ];

        let row = header_row(&data, &theme, 57);
        assert_eq!(row.matches("Nov").count(), 2, "{row:?}");
        assert!(row.ends_with("Nov"), "{row:?}");
    }

    #[test]
    fn a_narrow_heatmap_keeps_the_newest_weeks_on_screen() {
        // Twenty weeks, the last one busy. At 14 columns only the last ten weeks fit, so
        // the busy week has to be the rightmost cell of the Monday row.
        let quiet = || {
            (0..7)
                .map(|_| HeatmapCell {
                    intensity: 0,
                    is_future: false,
                    is_padding: false,
                })
                .collect::<Vec<_>>()
        };
        let mut weeks = (0..20).map(|_| quiet()).collect::<Vec<_>>();
        weeks[19][0].intensity = 4;
        let data = HeatmapData {
            weeks,
            month_labels: Vec::new(),
        };

        let theme = Theme::builtin_dark();
        let mut terminal = Terminal::new(TestBackend::new(14, 10)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    HeatmapWidget {
                        data: &data,
                        theme: &theme,
                    },
                    Rect::new(0, 0, 14, 10),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let monday: String = (0..14)
            .map(|x| {
                buffer
                    .cell((x, 1))
                    .map(|cell| cell.symbol().to_string())
                    .unwrap_or_default()
            })
            .collect();

        assert!(
            monday.ends_with('█'),
            "the newest week is cut off: {monday:?}"
        );
    }

    #[test]
    fn a_narrow_all_time_heatmap_keeps_todays_week_in_march() {
        use crate::analytics::heatmap_data::build_heatmap_data;

        let today = NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        let events = [event_on(today, 10_000)];
        let data = build_heatmap_data(&events.iter().collect::<Vec<_>>(), TimeRange::All, today);

        // 10 March sits in week 10, well before the old window's right anchor. Nothing is
        // skipped at 36 shown weeks, so today's activity must still be drawn.
        let today_week = data
            .weeks
            .iter()
            .rposition(|week| week.iter().any(|cell| !cell.is_future))
            .unwrap();
        assert_eq!(today_week, 10);
        let column = ROW_LABEL_WIDTH + today_week;
        let rows = rendered_rows(&data, 40);
        let tuesday = &rows[today.weekday().num_days_from_monday() as usize + 1];
        let glyph = tuesday.chars().nth(column).unwrap();
        assert!(
            glyph != ' ' && glyph != '·',
            "today's activity is missing from the narrow grid: {tuesday:?}"
        );
        // The columns left over after today are empty future dots, never later activity.
        assert!(
            tuesday.chars().skip(column + 1).all(|ch| ch == '·'),
            "a week after today shows activity: {tuesday:?}"
        );

        let header = &rows[0];
        assert!(
            header.starts_with("    Jan"),
            "January was dropped: {header:?}"
        );
        assert!(
            header.contains("Mar"),
            "today's month is missing: {header:?}"
        );
        let end = 36; // 40 - ROW_LABEL_WIDTH, with nothing skipped.
        for (week, label) in &data.month_labels {
            if *week >= end {
                assert!(
                    !header.contains(label.as_str()),
                    "{label} lies outside the drawn weeks: {header:?}"
                );
            }
        }
    }

    #[test]
    fn a_narrow_all_time_heatmap_ends_at_todays_week_in_december() {
        use crate::analytics::heatmap_data::build_heatmap_data;

        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let events = [event_on(today, 10_000)];
        let data = build_heatmap_data(&events.iter().collect::<Vec<_>>(), TimeRange::All, today);

        let today_week = data
            .weeks
            .iter()
            .rposition(|week| week.iter().any(|cell| !cell.is_future))
            .unwrap();
        assert_eq!(today_week, 48);
        let skip = (today_week + 1).saturating_sub(36);
        let column = ROW_LABEL_WIDTH + (today_week - skip);
        let rows = rendered_rows(&data, 40);
        let tuesday = &rows[today.weekday().num_days_from_monday() as usize + 1];
        // The window ends at today's week, so today is the rightmost non-blank cell.
        assert_eq!(
            column + 1,
            tuesday.chars().count(),
            "today's week is not at the right edge: {tuesday:?}"
        );
        let glyph = tuesday.chars().nth(column).unwrap();
        assert!(
            glyph != ' ' && glyph != '·',
            "today's activity is missing from the narrow grid: {tuesday:?}"
        );

        let header = &rows[0];
        assert!(
            header.contains("Dec"),
            "today's month is missing: {header:?}"
        );
        for month in ["Jan", "Feb", "Mar"] {
            assert!(
                !header.contains(month),
                "{month} is outside the window: {header:?}"
            );
        }
    }

    #[test]
    fn every_heat_level_renders_a_distinct_colour() {
        for theme in [Theme::builtin_dark(), Theme::builtin_light()] {
            let (grid, _) = rendered_heat_colours(&theme);
            let expected = (0..HEAT_LEVELS as u8)
                .map(|level| theme.heat_level(level))
                .collect::<Vec<_>>();

            assert_eq!(
                grid.len(),
                expected.len(),
                "each of the levels must have its own colour, got {grid:?}"
            );
            for color in &expected {
                assert!(
                    grid.contains(color),
                    "{color:?} is missing from the rendered grid {grid:?}"
                );
            }
        }
    }

    #[test]
    fn the_legend_shows_the_same_colours_as_the_cells() {
        for theme in [Theme::builtin_dark(), Theme::builtin_light()] {
            let (grid, legend) = rendered_heat_colours(&theme);
            let expected = (0..HEAT_LEVELS as u8)
                .map(|level| theme.heat_level(level))
                .collect::<Vec<_>>();

            assert_eq!(
                legend.len(),
                expected.len(),
                "the legend must show every level once, got {legend:?}"
            );
            for color in &expected {
                assert!(legend.contains(color), "legend is missing {color:?}");
                assert!(grid.contains(color), "cells are missing {color:?}");
            }
        }
    }

    #[test]
    fn the_ramp_grows_ink_with_every_level() {
        // The glyphs are the level as well as the colour: each one covers more of the
        // cell than the one before it, so the ramp reads without colour.
        let covered: Vec<u32> = super::LEVEL_GLYPHS
            .iter()
            .map(|glyph| match glyph {
                '·' => 0,
                '░' => 1,
                '▒' => 2,
                '▓' => 3,
                '█' => 4,
                other => panic!("unexpected level glyph {other:?}"),
            })
            .collect();

        assert_eq!(covered.len(), HEAT_LEVELS);
        for pair in covered.windows(2) {
            assert!(pair[1] > pair[0], "the ramp must keep growing: {covered:?}");
        }
    }

    #[test]
    fn an_all_levels_row_occupies_exactly_one_cell_per_week() {
        // Every level glyph is one column wide: a row of all five levels takes the
        // label plus five cells, with nothing wrapping onto the next line and no
        // column pushed out of place.
        let theme = Theme::builtin_dark();
        let data = data_with_every_level();
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    HeatmapWidget {
                        data: &data,
                        theme: &theme,
                    },
                    Rect::new(0, 0, 40, 10),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let row: String = (0..buffer.area.width)
            .map(|x| {
                buffer
                    .cell((x, 1))
                    .map(|cell| cell.symbol().to_string())
                    .unwrap_or_default()
            })
            .collect();
        let row = row.trim_end().to_string();

        let mut expected = "Mon ".to_string();
        expected.extend(super::LEVEL_GLYPHS.iter());
        assert_eq!(row, expected, "one cell per week, no wrap: {row:?}");
    }

    #[test]
    fn calendar_year_header_shows_jan_through_dec_at_grid_and_card_widths() {
        use crate::analytics::heatmap_data::build_heatmap_data;
        use crate::utils::time::TimeRange;
        use chrono::NaiveDate;

        let theme = Theme::builtin_dark();
        let data = build_heatmap_data(
            &[],
            TimeRange::All,
            NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        );

        for width in [57u16, 68] {
            let row = header_row(&data, &theme, width);
            for month in [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ] {
                assert_eq!(
                    row.matches(month).count(),
                    1,
                    "expected {month} once at width {width}: {row:?}"
                );
            }
            assert!(row.starts_with("    Jan"), "Jan starts at col 0: {row:?}");
            assert!(row.ends_with("Dec"), "Dec ends the header: {row:?}");
        }
    }

    #[test]
    fn padding_cells_render_blank_while_in_year_future_cells_render_dots() {
        let theme = Theme::builtin_dark();
        let data = HeatmapData {
            weeks: vec![vec![
                HeatmapCell {
                    intensity: 0,
                    is_future: false,
                    is_padding: true,
                },
                HeatmapCell {
                    intensity: 0,
                    is_future: true,
                    is_padding: false,
                },
                HeatmapCell {
                    intensity: 4,
                    is_future: false,
                    is_padding: false,
                },
                HeatmapCell {
                    intensity: 0,
                    is_future: false,
                    is_padding: false,
                },
                HeatmapCell {
                    intensity: 0,
                    is_future: false,
                    is_padding: false,
                },
                HeatmapCell {
                    intensity: 0,
                    is_future: false,
                    is_padding: false,
                },
                HeatmapCell {
                    intensity: 0,
                    is_future: false,
                    is_padding: false,
                },
            ]],
            month_labels: vec![(0, "Jan".to_string())],
        };

        let mut terminal = Terminal::new(TestBackend::new(10, 9)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    HeatmapWidget {
                        data: &data,
                        theme: &theme,
                    },
                    Rect::new(0, 0, 10, 9),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer.cell((4, 1)).unwrap().symbol(), " ");
        assert_eq!(buffer.cell((4, 2)).unwrap().symbol(), "·");
        assert_eq!(buffer.cell((4, 3)).unwrap().symbol(), "█");
    }
}
