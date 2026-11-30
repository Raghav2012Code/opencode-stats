use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;

use crate::analytics::AnalyticsSnapshot;
use crate::config::app_config::Brand;
use crate::ui::theme::Theme;
use crate::ui::widgets::common::{metric_line_within, two_columns};
use crate::ui::widgets::heatmap::HeatmapWidget;
use crate::utils::formatting::{format_price_summary, format_tokens};

/// The metric block stays a compact two-column card. Splitting the whole terminal leaves a
/// canyon between the columns on a wide screen, which reads as a broken layout.
const STATS_WIDTH: u16 = 64;

/// `57/94`: active days out of the days since first use, or the bare count when the
/// span is unknown.
fn active_days_value(active_days: usize, span: usize) -> String {
    if span > 0 {
        format!("{active_days}/{span}")
    } else {
        active_days.to_string()
    }
}

struct OverviewRegions {
    heatmap: Option<Rect>,
    legend: Option<Rect>,
    spacer: Option<Rect>,
    favorite: Option<Rect>,
    stats: Option<Rect>,
    fun: Option<Rect>,
}

/// Normal `>= 18`-row bodies keep the full layout; shorter terminals drop optional
/// chrome first and omit the 8-row heatmap below 15 rows so metrics never clip.
fn overview_regions(area: Rect) -> OverviewRegions {
    let mut regions = OverviewRegions {
        heatmap: None,
        legend: None,
        spacer: None,
        favorite: None,
        stats: None,
        fun: None,
    };

    match area.height {
        0 => {}
        1 => {
            regions.favorite = Some(area);
        }
        2..=7 => {
            let [favorite, stats] =
                Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
            regions.favorite = Some(favorite);
            regions.stats = Some(stats);
        }
        8..=14 => {
            let [favorite, stats, fun, _rest] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(6),
                Constraint::Length(1),
                Constraint::Fill(1),
            ])
            .areas(area);
            regions.favorite = Some(favorite);
            regions.stats = Some(stats);
            regions.fun = Some(fun);
        }
        15 => {
            let [heatmap, favorite, stats] = Layout::vertical([
                Constraint::Length(8),
                Constraint::Length(1),
                Constraint::Length(6),
            ])
            .areas(area);
            regions.heatmap = Some(heatmap);
            regions.favorite = Some(favorite);
            regions.stats = Some(stats);
        }
        16 => {
            let [heatmap, favorite, stats, fun] = Layout::vertical([
                Constraint::Length(8),
                Constraint::Length(1),
                Constraint::Length(6),
                Constraint::Length(1),
            ])
            .areas(area);
            regions.heatmap = Some(heatmap);
            regions.favorite = Some(favorite);
            regions.stats = Some(stats);
            regions.fun = Some(fun);
        }
        17 => {
            let [heatmap, legend, favorite, stats, fun] = Layout::vertical([
                Constraint::Length(8),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(6),
                Constraint::Length(1),
            ])
            .areas(area);
            regions.heatmap = Some(heatmap);
            regions.legend = Some(legend);
            regions.favorite = Some(favorite);
            regions.stats = Some(stats);
            regions.fun = Some(fun);
        }
        _ => {
            let [heatmap, legend, spacer, favorite, stats, fun] = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(8),
                    Constraint::Length(1),
                    Constraint::Length(1),
                    Constraint::Length(1),
                    Constraint::Length(6),
                    Constraint::Length(1),
                ])
                .areas(area);
            regions.heatmap = Some(heatmap);
            regions.legend = Some(legend);
            regions.spacer = Some(spacer);
            regions.favorite = Some(favorite);
            regions.stats = Some(stats);
            regions.fun = Some(fun);
        }
    }

    regions
}

pub fn render_overview(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    snapshot: &AnalyticsSnapshot,
    brand: &Brand,
    theme: &Theme,
) {
    let regions = overview_regions(area);

    if let Some(heatmap) = regions.heatmap {
        frame.render_widget(
            HeatmapWidget {
                data: &snapshot.heatmap,
                theme,
            },
            heatmap,
        );
    }

    if let Some(legend) = regions.legend {
        frame.render_widget(
            Paragraph::new(crate::ui::widgets::heatmap::heatmap_legend_line(theme)),
            legend,
        );
    }
    if let Some(spacer) = regions.spacer {
        frame.render_widget(Paragraph::new(""), spacer);
    }

    // A configured tagline replaces the header line; otherwise the favourite model
    // shows exactly as before.
    if let Some(favorite) = regions.favorite {
        let header = match brand.tagline.as_deref() {
            Some(tagline) => Line::from(Span::styled(tagline.to_string(), theme.accent_style())),
            None => {
                let favorite_model = snapshot
                    .models
                    .first()
                    .map(|row| row.id.clone())
                    .unwrap_or_else(|| "n/a".to_string());
                Line::from(vec![
                    Span::styled("Favorite model: ", theme.muted_style()),
                    Span::styled(favorite_model, theme.accent_style()),
                ])
            }
        };
        frame.render_widget(Paragraph::new(header), favorite);
    }

    if let Some(stats) = regions.stats {
        let stats = Rect {
            width: stats.width.min(STATS_WIDTH),
            ..stats
        };
        let [left, right] = two_columns(stats);
        let (left_width, right_width) = (left.width as usize, right.width as usize);

        let left_text = Text::from(vec![
            metric_line_within(
                "Total tokens: ",
                format_tokens(snapshot.overview.total_tokens),
                left_width,
                theme,
            ),
            metric_line_within(
                "Input: ",
                format_tokens(snapshot.overview.input_tokens),
                left_width,
                theme,
            ),
            metric_line_within(
                "Output: ",
                format_tokens(snapshot.overview.output_tokens),
                left_width,
                theme,
            ),
            metric_line_within(
                "Cache: ",
                format_tokens(snapshot.overview.cache_tokens),
                left_width,
                theme,
            ),
            metric_line_within(
                "Models used: ",
                snapshot.overview.models_used.to_string(),
                left_width,
                theme,
            ),
            metric_line_within(
                "Active days: ",
                active_days_value(
                    snapshot.overview.active_days,
                    snapshot.overview.active_days_span,
                ),
                left_width,
                theme,
            ),
        ]);
        frame.render_widget(Paragraph::new(left_text), left);

        let right_text = Text::from(vec![
            metric_line_within(
                "Total cost: ",
                format_price_summary(&snapshot.overview.total_cost),
                right_width,
                theme,
            ),
            metric_line_within(
                "Sessions: ",
                snapshot.overview.sessions.to_string(),
                right_width,
                theme,
            ),
            metric_line_within(
                "Messages: ",
                snapshot.overview.messages.to_string(),
                right_width,
                theme,
            ),
            metric_line_within(
                "Prompts: ",
                snapshot.overview.prompts.to_string(),
                right_width,
                theme,
            ),
            metric_line_within(
                "Current streak: ",
                snapshot.overview.current_streak.to_string(),
                right_width,
                theme,
            ),
            metric_line_within(
                "Longest streak: ",
                snapshot.overview.longest_streak.to_string(),
                right_width,
                theme,
            ),
        ]);
        frame.render_widget(Paragraph::new(right_text), right);
    }

    // With the comparison off the row stays blank, so the layout below never moves.
    if let Some(fun) = regions.fun {
        if brand.show_comparison {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    &snapshot.overview.fun_comparison,
                    theme.comparison_style(),
                ))),
                fun,
            );
        } else {
            frame.render_widget(Paragraph::new(""), fun);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::analytics::heatmap_data::HeatmapData;
    use crate::analytics::model_stats::ModelChartData;
    use crate::analytics::{AnalyticsSnapshot, OverviewStats};
    use crate::config::app_config::Brand;
    use crate::ui::theme::Theme;
    use crate::utils::pricing::PriceSummary;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;

    fn test_snapshot() -> AnalyticsSnapshot {
        AnalyticsSnapshot {
            overview: OverviewStats {
                total_tokens: 0,
                input_tokens: 0,
                output_tokens: 0,
                cache_tokens: 0,
                total_cost: PriceSummary::default(),
                sessions: 0,
                messages: 0,
                prompts: 0,
                models_used: 0,
                active_days: 7,
                active_days_span: 0,
                current_streak: 2,
                longest_streak: 5,
                fun_comparison: String::new(),
            },
            models: Vec::new(),
            chart: ModelChartData {
                x_bounds: [0.0, 1.0],
                y_bounds: [0.0, 1.0],
                x_labels: Vec::new(),
                series: Vec::new(),
            },
            providers: Vec::new(),
            provider_chart: ModelChartData {
                x_bounds: [0.0, 1.0],
                y_bounds: [0.0, 1.0],
                x_labels: Vec::new(),
                series: Vec::new(),
            },
            sessions: Vec::new(),
            heatmap: HeatmapData {
                weeks: Vec::new(),
                month_labels: Vec::new(),
            },
        }
    }

    fn draw_overview_sized(width: u16, height: u16, snapshot: &AnalyticsSnapshot) -> Buffer {
        let theme = Theme::builtin_dark();
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                super::render_overview(frame, frame.area(), snapshot, &Brand::default(), &theme);
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn draw_overview(width: u16) -> Buffer {
        draw_overview_sized(width, 24, &test_snapshot())
    }

    fn buffer_text(buffer: &Buffer) -> String {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn column_of(buffer: &Buffer, needle: &str) -> Option<usize> {
        (0..buffer.area.height).find_map(|y| {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
                .collect();
            row.find(needle)
        })
    }

    #[test]
    fn the_overview_shows_both_streaks_next_to_the_active_days() {
        let buffer = draw_overview(100);
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                if let Some(cell) = buffer.cell((x, y)) {
                    text.push_str(cell.symbol());
                }
            }
        }
        for expected in ["Active days: 7", "Current streak: 2", "Longest streak: 5"] {
            assert!(text.contains(expected), "missing {expected:?} in {text}");
        }
    }

    #[test]
    fn the_metric_block_stays_compact_on_a_wide_terminal() {
        let buffer = draw_overview(200);
        let left = column_of(&buffer, "Total tokens:").expect("the left column is drawn");
        let right = column_of(&buffer, "Total cost:").expect("the right column is drawn");

        assert_eq!(left, 0);
        assert!(
            right <= 40,
            "the right column starts at column {right}, not next to the left one"
        );
    }

    #[test]
    fn active_days_read_as_a_share_of_the_days_since_first_use() {
        assert_eq!(super::active_days_value(57, 94), "57/94");
        // No usage means no span: the bare count, never a misleading "0/0".
        assert_eq!(super::active_days_value(57, 0), "57");
        assert_eq!(super::active_days_value(0, 0), "0");
    }

    #[test]
    fn short_overview_keeps_stats_and_comparison_without_clipping() {
        let mut snapshot = test_snapshot();
        snapshot.overview.fun_comparison = "About 2 Harry Potter books".to_string();

        for height in [10, 14, 16, 17] {
            let text = buffer_text(&draw_overview_sized(100, height, &snapshot));
            for expected in [
                "Favorite model:",
                "Total tokens:",
                "Active days: 7",
                "Current streak: 2",
                "Longest streak: 5",
                "About 2 Harry Potter books",
            ] {
                assert!(
                    text.contains(expected),
                    "height {height} missing {expected:?} in:\n{text}"
                );
            }
        }

        // At 18+ rows the full desktop layout with the heatmap legend remains intact.
        let full = buffer_text(&draw_overview_sized(100, 19, &snapshot));
        assert!(full.contains("Less"), "missing heatmap legend:\n{full}");
        assert!(
            full.contains("About 2 Harry Potter books"),
            "missing comparison:\n{full}"
        );
    }
}
