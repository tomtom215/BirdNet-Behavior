//! The Trends charts: detections per day with its moving average, and species richness.
//!
//! "Is your yard getting busier?" is a question about a *direction*, and a column of
//! figures makes the reader do the subtraction. These draw the direction, and keep
//! three things honest that a plain line chart quietly drops:
//!
//! * the **daily values stay visible** under the smoothed line (thin columns, neutral),
//!   so how noisy the days were is part of the picture and the average is not mistaken
//!   for the data;
//! * the **previous period** is a ghost line on the same axis, aligned day for day, so
//!   "busier" means busier than something you can see;
//! * the **extremes** are named on the chart (the lowest and the highest day), and the
//!   axis starts at zero.
//!
//! A day the station was not listening is hatched (see `pages::listening`).
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::many_single_char_names,
    clippy::suboptimal_flops
)]

use std::fmt::Write as _;

use super::kit::{self, Col, Linear};
use super::{EMPTY, svg_a11y};
use crate::routes::pages::escape_html;

/// One day of a trend.
pub struct TrendPoint {
    /// ISO date, `YYYY-MM-DD`.
    pub date: String,
    /// The day's value.
    pub value: f64,
    /// A smoothed value for the same day, if there is one (a moving average).
    pub smooth: Option<f64>,
}

/// What a trend chart is told besides its points.
pub struct TrendOpts<'a> {
    /// `data-ck-id` and the prefix of the chart's gradient ids; unique on a page.
    pub id: &'a str,
    /// What is counted, plural (`detections`, `species`).
    pub unit: &'a str,
    /// What the smoothed line is called (`7-day average`); empty when there is none.
    pub smooth_name: &'a str,
    /// Draw the days as thin columns under a smoothed line (true), or as the line itself (false).
    pub bars: bool,
    /// The same number of days just before, for the ghost line; may be empty.
    pub prior: &'a [TrendPoint],
    /// Whether the station was listening each day; `None` claims nothing.
    pub listened: Option<&'a [bool]>,
    /// Whether the station was listening each day in [`prior`](Self::prior);
    /// `None` treats every prior point as listened. Keeps gap-filled offline
    /// days in the prior period out of the baseline quantiles and ghost line.
    pub prior_listened: Option<&'a [bool]>,
}

fn fmt(v: f64) -> String {
    if (v - v.round()).abs() < 0.05 {
        kit::thousands(v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

/// Minimum number of listened days required before claiming a baseline range
/// (10th–90th percentile) or a period-over-period comparison (Honesty Rule 10).
const MIN_BASELINE_DAYS: usize = 7;

/// Linearly interpolated quantile (`q` in `0.0..=1.0`) of a sorted non-empty
/// slice of finite values (Hyndman & Fan Type 7, matching R/NumPy/DuckDB
/// `quantile_cont`).
fn quantile_sorted(sorted: &[f64], q: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    let n = sorted.len();
    if n == 1 {
        return sorted[0];
    }
    let pos = q.clamp(0.0, 1.0) * (n - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f64;
    sorted[lo] + (sorted[hi] - sorted[lo]) * frac
}

/// Non-parametric baseline envelope (`p10`, `median`, `p90`, sample size `n`,
/// and whether it comes from the prior comparison period or the shown window).
#[derive(Clone, Copy, Debug)]
struct BaselineBand {
    p10: f64,
    median: f64,
    p90: f64,
    n: usize,
    from_prior: bool,
}

impl BaselineBand {
    fn from_values(mut values: Vec<f64>, from_prior: bool) -> Option<Self> {
        values.retain(|v| v.is_finite());
        if values.len() < MIN_BASELINE_DAYS {
            return None;
        }
        values.sort_by(f64::total_cmp);
        Some(Self {
            p10: quantile_sorted(&values, 0.10),
            median: quantile_sorted(&values, 0.50),
            p90: quantile_sorted(&values, 0.90),
            n: values.len(),
            from_prior,
        })
    }
}

/// A day-by-day trend as a picture, above the table it summarises.
///
/// With `bars`, each day is a thin neutral column and the smoothed series is the one
/// line in the chart's colour with a soft area beneath it; without, the series is the
/// line itself (species richness has no smoothing) with a dot a day. The previous period
/// is a ghost line; the busiest and quietest days are named; a crosshair and tooltip give
/// the day, its value, the average and the day it is compared with.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn trend_chart(points: &[TrendPoint], o: &TrendOpts<'_>) -> String {
    if points.len() < 2 {
        return EMPTY.to_string();
    }
    let n = points.len();
    let off = |i: usize| o.listened.is_some_and(|l| l.get(i).is_some_and(|on| !on));
    // The prior period lines up with the current one from the end.
    let prior_skip = o.prior.len().saturating_sub(n);
    let prior = &o.prior[prior_skip..];
    let prior_off = |k: usize| {
        o.prior_listened.is_some_and(|l| {
            let idx = if l.len() == o.prior.len() {
                prior_skip + k
            } else {
                k
            };
            l.get(idx).is_some_and(|on| !on)
        })
    };
    let prior_at = |i: usize| -> Option<&TrendPoint> {
        let shift = n - prior.len();
        let k = i.checked_sub(shift)?;
        (!prior_off(k)).then(|| &prior[k])
    };
    let line_of = |p: &TrendPoint| if o.bars { p.smooth } else { Some(p.value) };

    let top_data = points
        .iter()
        .enumerate()
        .filter(|(i, _)| !off(*i))
        .flat_map(|(_, p)| [p.value, p.smooth.unwrap_or(0.0)])
        .chain(
            prior
                .iter()
                .enumerate()
                .filter(|(k, _)| !prior_off(*k))
                .flat_map(|(_, p)| [p.value, p.smooth.unwrap_or(0.0)]),
        )
        .filter(|v| v.is_finite())
        .fold(0.0_f64, f64::max);
    let top = kit::count_ceiling(top_data);
    let rules = kit::count_ticks(top, 4);
    let widest = rules
        .iter()
        .map(|&v| kit::text_width(&kit::compact(v), 10.0))
        .fold(0.0_f64, f64::max);

    let w = 640.0_f64;
    // Reserve headroom above the plot top for the `"High ..."` note (`ck-note`,
    // authored 13 px, baseline at `y.at(hi) - 8`) when `chart-text.js` enlarges
    // it on a phone inside `div.viz-scroll`, while keeping the plot area height
    // (`162` units) unchanged.
    let pad_t = kit::top_headroom(8.0, 13.0, w, 300.0);
    let (pad_l, pad_r, pad_b) = (kit::axis_margin(widest, w), 12.0, 24.0);
    let plot_h = 162.0_f64;
    let h = pad_t + plot_h + pad_b;
    let plot_w = w - pad_l - pad_r;
    let slot = plot_w / n as f64;
    let x_at = |i: usize| pad_l + (i as f64 + 0.5) * slot;
    let y = Linear::new((0.0, top), (pad_t + plot_h, pad_t));
    let base = pad_t + plot_h;
    let g = kit::id_safe(&format!("g-{}", o.id));

    // The columns the readout reads: day, value, average, previous.
    let mut series: Vec<(String, String)> =
        vec![(capitalise(o.unit), "var(--chart-other)".to_string())];
    if o.bars && !o.smooth_name.is_empty() {
        series.push((capitalise(o.smooth_name), "var(--chart-annot)".to_string()));
    } else {
        series[0].1 = "var(--chart-annot)".to_string();
    }
    let has_prior = (0..prior.len()).any(|k| !prior_off(k));
    if has_prior {
        series.push(("Before".to_string(), "var(--chart-axis)".to_string()));
    }
    let label_of =
        |iso: &str| kit::civil_label(iso, 0).unwrap_or_else(|| (iso.to_string(), iso.to_string()));
    // Non-parametric expected-range band (10th–90th percentile of listened days;
    // CHT-06). Prefer the prior period as an out-of-sample baseline when it has
    // at least 7 listened days; otherwise fall back to the shown listened days.
    let current_vals: Vec<f64> = points
        .iter()
        .enumerate()
        .filter(|(i, p)| !off(*i) && p.value.is_finite())
        .map(|(_, p)| p.value)
        .collect();
    let prior_vals: Vec<f64> = prior
        .iter()
        .enumerate()
        .filter(|(k, p)| !prior_off(*k) && p.value.is_finite())
        .map(|(_, p)| p.value)
        .collect();
    let band = BaselineBand::from_values(prior_vals, true)
        .or_else(|| BaselineBand::from_values(current_vals.clone(), false));
    let is_unusual_high = |i: usize, v: f64| -> bool {
        !off(i) && v.is_finite() && band.is_some_and(|b| b.p90 > b.p10 && v > b.p90 + f64::EPSILON)
    };
    let unusual_high_count = points
        .iter()
        .enumerate()
        .filter(|&(i, p)| is_unusual_high(i, p.value))
        .count();

    let cols: Vec<Col> = points
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let mut values = vec![if off(i) { None } else { Some(p.value) }];
            if o.bars && !o.smooth_name.is_empty() {
                values.push(p.smooth);
            }
            if has_prior {
                values.push(prior_at(i).and_then(line_of));
            }
            let note = if off(i) {
                Some("The station was not listening".to_string())
            } else {
                let mut parts: Vec<String> = Vec::new();
                if let Some(q) = prior_at(i) {
                    parts.push(format!("Compared with {}", label_of(&q.date).1));
                }
                if is_unusual_high(i, p.value)
                    && let Some(b) = band
                {
                    parts.push(format!("Above usual range ({}–{})", fmt(b.p10), fmt(b.p90)));
                }
                (!parts.is_empty()).then(|| parts.join(" · "))
            };
            Col {
                label: label_of(&p.date).1,
                values,
                note,
            }
        })
        .collect();

    // The line is drawn in runs of days the station was listening: on a day it was off there is
    // no value to draw, so the line stops there rather than diving to a zero it never measured.
    let mut runs: Vec<Vec<(f64, f64)>> = vec![Vec::new()];
    for (i, p) in points.iter().enumerate() {
        match line_of(p).filter(|v| v.is_finite()) {
            Some(v) if !off(i) => runs.last_mut().expect("a run").push((x_at(i), y.at(v))),
            _ => {
                if runs.last().is_some_and(|r| !r.is_empty()) {
                    runs.push(Vec::new());
                }
            }
        }
    }
    runs.retain(|r| !r.is_empty());
    let ys: Vec<serde_json::Value> = points
        .iter()
        .map(|p| {
            line_of(p)
                .filter(|v| v.is_finite())
                .map_or(serde_json::Value::Null, |v| {
                    serde_json::json!((y.at(v) * 10.0).round() / 10.0)
                })
        })
        .collect();

    let mut svg = String::with_capacity(10 * 1024);
    // Direct statistical takeaway right above the chart (UIR-34 + CHT-06):
    // plain-English verdict for backyard enthusiasts alongside median, P10–P90
    // usual range, and listened sample sizes for researchers. Omitted when fewer
    // than 7 listened days exist (Honesty Rule 10).
    let takeaway = build_takeaway(&current_vals, band, unusual_high_count, o.unit);
    let _ = write!(
        svg,
        r#"<div class="viz-chart ck">{takeaway}<div class="viz-scroll"><svg width="100%" viewBox="0 0 {w:.0} {h:.0}" role="img" class="viz-svg-block viz-trend ck-in" data-ck-id="{id}" data-ck-label="Left and right read each day."{attrs} data-ck-ys="{ys}">"#,
        id = escape_html(o.id),
        attrs = kit::cols_attrs(&cols, &series, x_at(0), x_at(n - 1), false, o.unit, None),
        ys = escape_html(&serde_json::Value::Array(ys).to_string()),
    );
    svg.push_str(&svg_a11y(
        "Daily trend",
        &format!(
            "{} per day, {n} days, as {}{}.",
            o.unit,
            if o.bars {
                "daily columns with a smoothed line over them"
            } else {
                "a line"
            },
            if has_prior {
                ", with the period before as a faint line"
            } else {
                ""
            },
        ),
    ));
    // The day columns fade from the neutral; a chart that is only a line has none.
    if o.bars {
        svg.push_str(&kit::gradient_defs(&g, &["ck-cother".to_string()]));
    }
    if (0..n).any(off) {
        let _ = write!(svg, "<defs>{}</defs>", kit::nodata_pattern(&g));
    }
    // Reverse the area's fade: strong at the line, gone at the baseline.
    let _ = write!(
        svg,
        r#"<defs><linearGradient id="{g}-area" class="ck-gr ck-cink" x1="0" y1="0" x2="0" y2="1"><stop class="a" offset="0" stop-opacity=".30"/><stop class="a" offset="1" stop-opacity="0"/></linearGradient></defs>"#
    );

    for &v in &rules {
        let yy = y.at(v);
        if v > 0.0 {
            let _ = write!(
                svg,
                r#"<line class="ck-grid" x1="{pad_l:.1}" y1="{yy:.1}" x2="{x2:.1}" y2="{yy:.1}"/>"#,
                x2 = pad_l + plot_w
            );
        }
        let _ = write!(
            svg,
            r#"<text class="mono ck-lbl" x="{tx:.1}" y="{ty:.1}" text-anchor="end" font-size="10">{l}</text>"#,
            tx = pad_l - 6.0,
            ty = yy + 3.5,
            l = kit::compact(v),
        );
    }
    if let Some(b) = band
        && b.p90 > b.p10
    {
        let y_hi = y.at(b.p90.min(top));
        let y_lo = y.at(b.p10.max(0.0));
        let bh = (y_lo - y_hi).max(1.0);
        let _ = write!(
            svg,
            r#"<rect class="ck-band" x="{pad_l:.1}" y="{y_hi:.1}" width="{plot_w:.1}" height="{bh:.1}"/>"#,
        );
    }
    for i in (0..n).filter(|&i| off(i)) {
        let _ = write!(
            svg,
            r#"<rect x="{x:.1}" y="{pad_t:.1}" width="{slot:.1}" height="{plot_h:.1}" fill="url(#{g}-nd)"/>"#,
            x = x_at(i) - slot / 2.0,
        );
    }

    // The days themselves, thin and neutral, when there is a smoothed line over them.
    if o.bars {
        let bw = (slot * 0.5).clamp(2.0, 14.0);
        svg.push_str("<g>");
        for (i, p) in points.iter().enumerate() {
            if p.value <= 0.0 || off(i) {
                continue;
            }
            let d = kit::bar_path(
                x_at(i) - bw / 2.0,
                y.at(p.value),
                bw,
                base - y.at(p.value),
                (bw / 2.0).min(3.0),
            );
            let _ = write!(
                svg,
                r#"<path class="ck-grow" d="{d}" fill="url(#{g}-ck-cother)" data-style="--i:{i}"/>"#
            );
        }
        svg.push_str("</g>");
    }
    let _ = write!(
        svg,
        r#"<line class="ck-axis" x1="{pad_l:.1}" y1="{base:.1}" x2="{x2:.1}" y2="{base:.1}"/>"#,
        x2 = pad_l + plot_w
    );

    // The period before, behind the line it is compared with, broken into runs
    // across un-listened prior days so offline gaps never dive to zero.
    if has_prior {
        let mut ghost_runs: Vec<Vec<(f64, f64)>> = vec![Vec::new()];
        for i in 0..n {
            match prior_at(i).and_then(line_of).filter(|v| v.is_finite()) {
                Some(v) => ghost_runs
                    .last_mut()
                    .expect("a ghost run")
                    .push((x_at(i), y.at(v))),
                None => {
                    if ghost_runs.last().is_some_and(|r| !r.is_empty()) {
                        ghost_runs.push(Vec::new());
                    }
                }
            }
        }
        for run in ghost_runs.iter().filter(|r| r.len() >= 2) {
            let _ = write!(
                svg,
                r#"<path class="ck-ghost" d="{}"/>"#,
                kit::monotone_path(run, false)
            );
        }
    }
    // Area, then line, one run at a time.
    for run in runs.iter().filter(|r| r.len() >= 2) {
        let curve = kit::monotone_path(run, false);
        let (xa, xb) = (run[0].0, run[run.len() - 1].0);
        let _ = write!(
            svg,
            r#"<path class="ck-area" d="{curve} L{xb:.1},{base:.1} L{xa:.1},{base:.1} Z" fill="url(#{g}-area)"/><path class="ck-line ck-cink ck-drawn" d="{curve}" pathLength="1"/>"#,
        );
    }
    if !o.bars {
        for (i, p) in points.iter().enumerate() {
            if off(i) || !p.value.is_finite() {
                continue;
            }
            let _ = write!(
                svg,
                r#"<circle class="ck-ring ck-cink ck-fadein" cx="{:.1}" cy="{:.1}" r="3"/>"#,
                x_at(i),
                y.at(p.value)
            );
        }
    }

    // The extremes of the *days* (not of the average), named where they happened.
    let counted: Vec<(usize, f64)> = points
        .iter()
        .enumerate()
        .filter(|(i, p)| !off(*i) && p.value.is_finite())
        .map(|(i, p)| (i, p.value))
        .collect();
    if counted.len() >= 3 {
        let hi = counted
            .iter()
            .copied()
            .max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0)))
            .unwrap_or(counted[0]);
        let lo = counted
            .iter()
            .copied()
            .min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)))
            .unwrap_or(counted[0]);
        let mut placed: Vec<(f64, f64)> = Vec::new(); // (x_start, x_end) of labels, so two never overlap
        for (tag, (i, v), above) in [("High", hi, true), ("Low", lo, false)] {
            if (hi.1 - lo.1).abs() < f64::EPSILON && tag == "Low" {
                continue;
            }
            let text = format!(
                "{tag} {} \u{b7} {}",
                kit::compact(v),
                label_of(&points[i].date).0
            );
            let tw = kit::note_width(&text);
            let x = x_at(i);
            let (anchor, x0, x1) = if x + tw / 2.0 > pad_l + plot_w {
                ("end", x - tw, x)
            } else if x - tw / 2.0 < pad_l {
                ("start", x, x + tw)
            } else {
                ("middle", x - tw / 2.0, x + tw / 2.0)
            };
            let yy = if above {
                y.at(v) - 8.0
            } else {
                (y.at(v) + 16.0).min(base - 4.0)
            };
            if placed.iter().any(|&(a, b)| x0 < b + 6.0 && x1 > a - 6.0) && !above {
                continue; // the legend and the tooltip carry it
            }
            placed.push((x0, x1));
            let _ = write!(
                svg,
                r#"<circle class="ck-ring-annot ck-fadein" cx="{x:.1}" cy="{cy:.1}" r="3"/><text class="ck-note ck-halo ck-fadein" x="{x:.1}" y="{yy:.1}" text-anchor="{anchor}">{t}</text>"#,
                cy = y.at(v),
                t = escape_html(&text),
            );
        }
    }

    // Highlight days strictly above the 90th-percentile baseline band (CHT-06).
    // Drawn after the extreme dots as an outer halo ring so it frames both daily
    // dots and the peak marker cleanly without being painted over.
    if band.is_some() {
        for (i, p) in points.iter().enumerate() {
            if is_unusual_high(i, p.value) {
                let _ = write!(
                    svg,
                    r#"<circle class="ck-unusual ck-fadein" cx="{:.1}" cy="{:.1}" r="5.2"/>"#,
                    x_at(i),
                    y.at(p.value),
                );
            }
        }
    }

    // First, middle and last date.
    for (n_i, i) in super::timeline::axis_columns(n, 6).into_iter().enumerate() {
        let (short, _) = label_of(&points[i].date);
        let cols_n = super::timeline::axis_columns(n, 6).len();
        let (anchor, x) = if n_i == 0 {
            ("start", pad_l)
        } else if n_i + 1 == cols_n {
            ("end", pad_l + plot_w)
        } else {
            ("middle", x_at(i))
        };
        let _ = write!(
            svg,
            r#"<text class="mono ck-lbl" x="{x:.1}" y="{y:.1}" text-anchor="{anchor}" font-size="10">{l}</text>"#,
            y = h - 6.0,
            l = escape_html(&short),
        );
    }
    // The crosshair and its marker.
    let _ = write!(
        svg,
        r#"<line class="ck-cursor" x1="{pad_l:.1}" y1="{pad_t:.1}" x2="{pad_l:.1}" y2="{base:.1}" visibility="hidden"/><circle class="ck-dot ck-cink" cx="{pad_l:.1}" cy="{base:.1}" r="4" visibility="hidden"/>"#,
    );
    svg.push_str("</svg></div>");

    // The key: what each mark is.
    svg.push_str(r#"<div class="ck-scale ck-trendkey">"#);
    if o.bars && !o.smooth_name.is_empty() {
        let _ = write!(
            svg,
            r#"<span class="bnb-meta"><i class="ck-keyline ck-cink"></i> {}</span><span class="bnb-meta"><i class="ck-keybar"></i> Each day</span>"#,
            escape_html(o.smooth_name),
        );
    } else {
        let _ = write!(
            svg,
            r#"<span class="bnb-meta"><i class="ck-keyline ck-cink"></i> {}</span>"#,
            escape_html(&capitalise(o.unit))
        );
    }
    if has_prior {
        svg.push_str(r#"<span class="bnb-meta"><i class="ck-keyline ck-keyghost"></i> The period before</span>"#);
    }
    if let Some(b) = band
        && b.p90 > b.p10
    {
        let _ = write!(
            svg,
            r#"<span class="bnb-meta"><i class="ck-keyband" aria-hidden="true"></i> Usual range (P10–P90: {}–{}, n={})</span>"#,
            fmt(b.p10),
            fmt(b.p90),
            b.n,
        );
    }
    if unusual_high_count > 0 {
        svg.push_str(
            r#"<span class="bnb-meta"><i class="ck-keyunusual" aria-hidden="true"></i> Above P90</span>"#,
        );
    }
    if (0..n).any(off) {
        svg.push_str(r#"<span class="bnb-meta"><i class="ck-off" aria-hidden="true"></i> Not listening</span>"#);
    }
    svg.push_str("</div>");
    // Click-free text equivalent of the picture.
    let first = points.first().map_or(0.0, |p| p.value);
    let last = points.last().map_or(0.0, |p| p.value);
    let _ = write!(
        svg,
        r#"<p class="sr-only viz-readout">{}</p></div>"#,
        escape_html(&format!(
            "{} {} per day over {n} days, from {} on {} to {} on {}.",
            capitalise(o.unit),
            "",
            fmt(first),
            label_of(&points[0].date).1,
            fmt(last),
            label_of(&points[n - 1].date).1
        )),
    );
    svg
}

/// Plain-English verdict + exact non-parametric summary for the Trends card
/// (UIR-34 + CHT-06). Empty when fewer than [`MIN_BASELINE_DAYS`] listened days
/// exist so the chart never over-claims from a handful of days.
fn build_takeaway(
    current_vals: &[f64],
    band: Option<BaselineBand>,
    unusual_high: usize,
    unit: &str,
) -> String {
    let Some(cur) = BaselineBand::from_values(current_vals.to_vec(), false) else {
        return String::new();
    };
    let safe_unit = escape_html(unit);
    let (headline, first_detail) = match band {
        Some(prior) if prior.from_prior && prior.median > 0.0 => {
            let pct = ((cur.median - prior.median) / prior.median * 100.0).round();
            let head = if pct >= 10.0 {
                format!(
                    "<strong>Busier than the prior {} listened days (+{pct:.0}% median).</strong>",
                    prior.n
                )
            } else if pct <= -10.0 {
                format!(
                    "<strong>Quieter than the prior {} listened days ({pct:.0}% median).</strong>",
                    prior.n
                )
            } else {
                format!(
                    "<strong>Steady compared with the prior {} listened days.</strong>",
                    prior.n
                )
            };
            (
                head,
                format!(
                    "Median {} {safe_unit}/day (n={} listened days)",
                    fmt(cur.median),
                    cur.n
                ),
            )
        }
        _ => (
            format!(
                "<strong>Typical day: {} {safe_unit}.</strong>",
                fmt(cur.median)
            ),
            format!("n={} listened days", cur.n),
        ),
    };
    let mut details = vec![first_detail];
    if let Some(b) = band
        && b.p90 > b.p10
    {
        let scope = if b.from_prior { "prior" } else { "window" };
        details.push(format!(
            "usual {scope} range {}–{} (P10–P90)",
            fmt(b.p10),
            fmt(b.p90)
        ));
    }
    if unusual_high > 0 {
        let day_word = if unusual_high == 1 { "day" } else { "days" };
        details.push(format!("{unusual_high} unusual high {day_word} above P90"));
    }
    format!(
        r#"<p class="ck-trend-take">{headline} {}.</p>"#,
        details.join(" · ")
    )
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or_else(String::new, |f| {
        f.to_uppercase().collect::<String>() + c.as_str()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// N25-06: a trend is one total, not a species, so it wears no species' colour. It was
    /// `ck-cink` and `--chart-1`, the colour of the station's most heard bird.
    #[test]
    fn a_trend_wears_no_species_colour() {
        for bars in [true, false] {
            let svg = trend_chart(&trend(&[33.0, 31.0, 32.0, 34.0, 33.0]), &opts(&[], bars));
            assert!(svg.contains("ck-line"), "precondition: the line is drawn");
            assert_eq!(
                super::super::kit::species_colours_in(&svg),
                Vec::<String>::new()
            );
        }
    }

    fn trend(values: &[f64]) -> Vec<TrendPoint> {
        values
            .iter()
            .enumerate()
            .map(|(i, v)| TrendPoint {
                date: format!("2026-10-{:02}", i + 6),
                value: *v,
                smooth: if i >= 2 { Some(*v - 1.0) } else { None },
            })
            .collect()
    }

    fn opts(prior: &[TrendPoint], bars: bool) -> TrendOpts<'_> {
        TrendOpts {
            id: "t",
            unit: if bars { "detections" } else { "species" },
            smooth_name: if bars { "7-day average" } else { "" },
            bars,
            prior,
            listened: None,
            prior_listened: None,
        }
    }

    /// The question is about a direction, so: an axis from zero with round rules, the
    /// first and last dates, a tooltip for every day, and the smoothed series as the one
    /// line in the chart's colour over neutral columns.
    #[test]
    fn the_trend_chart_has_an_axis_dates_and_one_coloured_line() {
        let svg = trend_chart(&trend(&[33.0, 31.0, 32.0, 34.0, 33.0]), &opts(&[], true));
        for label in [">0<", ">20<", ">40<"] {
            assert!(svg.contains(label), "axis {label}: {svg}");
        }
        for date in [">6 Oct<", ">10 Oct<"] {
            assert!(svg.contains(date), "{date}: {svg}");
        }
        assert!(svg.contains("&quot;Tue 6 Oct&quot;,[33.0,null]"), "{svg}");
        assert_eq!(
            svg.matches(r#"fill="url(#g-t-ck-cother)""#).count(),
            5,
            "five day columns: {svg}"
        );
        assert_eq!(
            svg.matches(r#"class="ck-line ck-cink ck-drawn""#).count(),
            1,
            "one line: {svg}"
        );
        assert!(
            !svg.contains("oklch(") && !svg.contains("fill-opacity"),
            "{svg}"
        );
    }

    /// Without smoothing the series is the line, with a dot a day.
    #[test]
    fn a_trend_without_bars_is_a_line_with_a_dot_per_day() {
        let svg = trend_chart(&trend(&[13.0, 12.0, 14.0]), &opts(&[], false));
        assert!(!svg.contains("ck-cother"), "{svg}");
        assert_eq!(
            svg.matches(r#"<circle class="ck-ring ck-cink ck-fadein""#)
                .count(),
            3,
            "a dot a day: {svg}"
        );
        assert!(trend_chart(&trend(&[1.0]), &opts(&[], true)).contains("Not enough data"));
    }

    /// The previous period is a ghost line behind the current one, aligned from the
    /// end, and the tooltip says which day each point is compared with.
    #[test]
    fn the_previous_period_is_a_ghost_aligned_day_for_day() {
        let now = trend(&[10.0, 12.0, 14.0, 16.0]);
        let before: Vec<TrendPoint> = (0..4)
            .map(|i| TrendPoint {
                date: format!("2026-09-{:02}", i + 20),
                value: 8.0 + f64::from(i),
                smooth: Some(8.0 + f64::from(i)),
            })
            .collect();
        let svg = trend_chart(&now, &opts(&before, true));
        assert_eq!(svg.matches(r#"class="ck-ghost""#).count(), 1, "{svg}");
        assert!(svg.contains("Compared with Sun 20 Sep"), "{svg}");
        assert!(svg.contains("The period before"), "{svg}");
        // A shorter prior lines up with the *latest* days; the earliest have nothing to compare to.
        let short = trend_chart(&now, &opts(&before[2..], true));
        assert!(
            short.contains("&quot;Tue 6 Oct&quot;,[10.0,null,null]]"),
            "no prior column for the first days: {short}"
        );
        assert!(short.contains("Compared with Tue 22 Sep"), "{short}");
    }

    /// The days' own extremes are named, once each, and a flat series names neither twice.
    #[test]
    fn the_busiest_and_quietest_days_are_named() {
        let svg = trend_chart(&trend(&[30.0, 12.0, 45.0, 20.0, 25.0]), &opts(&[], true));
        assert!(svg.contains("High 45 \u{b7} 8 Oct"), "{svg}");
        assert!(svg.contains("Low 12 \u{b7} 7 Oct"), "{svg}");
        let flat = trend_chart(&trend(&[5.0, 5.0, 5.0, 5.0]), &opts(&[], true));
        assert_eq!(
            flat.matches("High 5").count() + flat.matches("Low 5").count(),
            1,
            "{flat}"
        );
    }

    /// A day the station was off is hatched, has no value in its tooltip and says why: it is not a zero.
    #[test]
    fn a_day_the_station_was_off_is_not_a_zero() {
        let pts = trend(&[10.0, 0.0, 14.0, 16.0]);
        let listened = [true, false, true, true];
        let mut o = opts(&[], true);
        o.listened = Some(&listened);
        let svg = trend_chart(&pts, &o);
        assert!(svg.contains("&quot;Wed 7 Oct&quot;,[null,"), "{svg}");
        assert!(svg.contains("The station was not listening"), "{svg}");
        assert!(svg.contains("-nd)"), "{svg}");
    }

    /// The line stops where the station was off and starts again after it: it does not dive to a
    /// zero that was never measured and climb out of it.
    #[test]
    fn the_line_breaks_where_the_station_was_off() {
        let pts = trend(&[10.0, 12.0, 0.0, 14.0, 16.0]);
        let listened = [true, true, false, true, true];
        let mut o = opts(&[], false);
        o.listened = Some(&listened);
        let svg = trend_chart(&pts, &o);
        assert_eq!(
            svg.matches(r#"class="ck-line ck-cink ck-drawn""#).count(),
            2,
            "two runs, not one line through a zero: {svg}"
        );
        // Nothing is drawn at the off day: not a dot, not a point of the line.
        assert_eq!(
            svg.matches(r#"<circle class="ck-ring ck-cink ck-fadein""#)
                .count(),
            4,
            "{svg}"
        );
        // Whole days listened to: one line, as before.
        o.listened = None;
        assert_eq!(
            trend_chart(&pts, &o)
                .matches(r#"class="ck-line ck-cink ck-drawn""#)
                .count(),
            1
        );
    }

    /// A huge or tiny day neither overflows the axis nor makes it unreadable.
    #[test]
    fn extreme_values_keep_the_axis_readable() {
        let svg = trend_chart(
            &trend(&[1_600_000.0, 3.0, 2.0, 900_000.0]),
            &opts(&[], true),
        );
        assert!(svg.contains(">2M<"), "{svg}");
        assert!(!svg.contains("NaN") && !svg.contains("inf"), "{svg}");
        let tiny = trend_chart(&trend(&[0.0, 0.0, 1.0]), &opts(&[], true));
        assert!(tiny.contains(">1<") && tiny.contains(">0<"), "{tiny}");
    }

    /// When the busiest day hits the axis ceiling (e.g. 50 against ceiling 50),
    /// the `"High ..."` note (`ck-note`, baseline `pad_t - 8`) must still leave
    /// enough room above its baseline inside `viewBox="0 0 ..."` for
    /// `chart-text.js` enlarging it to 9.5 CSS px on a ~300 px mobile card.
    #[test]
    fn high_label_at_ceiling_leaves_mobile_headroom() {
        let svg = trend_chart(&trend(&[10.0, 50.0, 20.0, 30.0]), &opts(&[], true));
        let label = svg
            .split("<text ")
            .find(|t| t.contains("High 50"))
            .expect("High label");
        let y: f64 = label
            .split("y=\"")
            .nth(1)
            .and_then(|r| r.split('"').next())
            .and_then(|v| v.parse().ok())
            .expect("numeric y");
        // At w = 640 on a 300 px phone, 9.5 CSS px is ~20.3 viewBox units,
        // whose Chromium bbox ascent is ~24.4 units.
        assert!(
            y >= 26.0,
            "High label baseline y = {y} leaves insufficient mobile headroom above y = 0"
        );
    }

    /// CHT-06 & UIR-34: with >= 7 listened baseline days, the chart draws a
    /// non-parametric P10–P90 usual-range band, flags a planted 5x spike above
    /// P90, and answers "busier or quieter?" in plain English with sample sizes;
    /// with fewer than 7 days it draws no band and makes no comparison claim.
    #[test]
    fn expected_range_band_flags_unusual_spikes_and_stays_quiet_below_seven_days() {
        let short = trend_chart(&trend(&[10.0, 12.0, 14.0, 16.0, 18.0]), &opts(&[], true));
        assert!(
            !short.contains("ck-band") && !short.contains("ck-trend-take"),
            "under 7 listened days draws no band or takeaway: {short}"
        );

        let prior_days: Vec<TrendPoint> = (0..10)
            .map(|i| TrendPoint {
                date: format!("2026-09-{:02}", i + 10),
                value: 18.0 + f64::from(i % 5), // 18..22, median 20, P90 ~22
                smooth: Some(20.0),
            })
            .collect();
        let mut cur_vals = vec![20.0, 19.0, 21.0, 20.0, 22.0, 18.0, 100.0, 20.0, 21.0, 19.0];
        let svg = trend_chart(&trend(&cur_vals), &opts(&prior_days, true));
        assert!(
            svg.contains(r#"class="ck-band""#),
            "P10–P90 band drawn: {svg}"
        );
        assert!(
            svg.contains(r#"class="ck-unusual ck-fadein""#),
            "5x spike day flagged above P90: {svg}"
        );
        assert!(
            svg.contains("ck-keyunusual") && svg.contains("Above P90"),
            "legend explains unusual-high outer ring when spikes exist: {svg}"
        );
        assert!(
            svg.find("ck-ring-annot").unwrap() < svg.find("ck-unusual").unwrap(),
            "outer unusual ring must draw after the peak dot so it is never obscured"
        );
        assert!(
            svg.contains("Above usual range") && svg.contains("1 unusual high day above P90"),
            "spike noted in tooltip and takeaway: {svg}"
        );
        assert!(
            svg.contains("Steady compared with the prior 10 listened days"),
            "median-based verdict stays steady despite single outlier: {svg}"
        );

        // Truly busier period (+50% median): plain-English headline reflects it.
        cur_vals.fill(30.0);
        let busier = trend_chart(&trend(&cur_vals), &opts(&prior_days, true));
        assert!(
            busier.contains("Busier than the prior 10 listened days (+50% median)"),
            "{busier}"
        );

        // Quieter period (-40% median): plain-English headline reflects it and omits Above P90 key.
        cur_vals.fill(12.0);
        let quieter = trend_chart(&trend(&cur_vals), &opts(&prior_days, true));
        assert!(
            quieter.contains("Quieter than the prior 10 listened days (-40% median)"),
            "{quieter}"
        );
        assert!(
            !quieter.contains("ck-keyunusual"),
            "no Above P90 legend item when zero days exceed P90: {quieter}"
        );

        // Window-only baseline (no prior period): concise takeaway without duplicated median.
        let window_only = trend_chart(
            &trend(&[18.0, 19.0, 20.0, 20.0, 21.0, 22.0, 20.0, 19.0]),
            &opts(&[], false),
        );
        assert!(
            window_only.contains("<strong>Typical day: 20 species.</strong> n=8 listened days")
                && window_only.contains("usual window range"),
            "{window_only}"
        );
    }

    /// Offline gap-filled zeros in the prior period must neither drag down the
    /// baseline quantiles (producing false "busier" claims) nor draw a ghost
    /// line through zero.
    #[test]
    fn offline_days_in_prior_period_never_bias_baseline_or_ghost_line() {
        let mut prior_days: Vec<TrendPoint> = (0..12)
            .map(|i| TrendPoint {
                date: format!("2026-09-{:02}", i + 10),
                value: if (4..8).contains(&i) { 0.0 } else { 20.0 },
                smooth: Some(if (4..8).contains(&i) { 0.0 } else { 20.0 }),
            })
            .collect();
        // Give listened prior days slight spread (18..22) so P90 > P10.
        for (i, p) in prior_days.iter_mut().enumerate() {
            if !(4..8).contains(&i) {
                p.value = 18.0 + (i % 5) as f64;
                p.smooth = Some(p.value);
            }
        }
        let prior_listened: Vec<bool> = (0..12).map(|i| !(4..8).contains(&i)).collect();
        let cur = trend(&[20.0; 12]);
        let mut o = opts(&prior_days, false);
        o.prior_listened = Some(&prior_listened);
        let svg = trend_chart(&cur, &o);
        // 8 listened prior days (indices 0..4 and 8..12) → ghost line splits into 2 runs.
        assert_eq!(
            svg.matches(r#"class="ck-ghost""#).count(),
            2,
            "ghost line must break across offline prior gap: {svg}"
        );
        assert!(
            svg.contains("Steady compared with the prior 8 listened days"),
            "offline zero-filled days must not bias median or sample count: {svg}"
        );
        assert!(
            !svg.contains("ck-unusual"),
            "steady 20-species days must not be flagged above P90: {svg}"
        );
    }
}
