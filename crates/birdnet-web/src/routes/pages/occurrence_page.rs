//! "Why isn't this bird heard here?" — the page that explains the station's
//! range filter (parity row P-3).
//!
//! The station asks a range model which species occur around its location in
//! each week of the year, and holds back any it scores below `SF_THRESH`. A
//! bird that is never heard is, sometimes, a bird the filter is dropping, and
//! until this page nothing said so: the filter is on a different thread, behind
//! a model file, and reports only a count to Prometheus.
//!
//! The page takes a name, finds the species the range model scores that match
//! it, and says in a sentence — with the model's real number and the real
//! threshold — whether the station admits each. Beneath, it lists the species
//! the station does admit this week. Every number is the filter's own decision
//! restated by [`crate::occurrence`]; nothing here recomputes it.
//!
//! When there is nothing to show — no location, no range model, no detection
//! daemon in this process, a model that would not run — the page says which, in
//! words. An empty list would read as "nothing occurs here".

use std::fmt::Write as _;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse as _, Response};
use axum::{Router, routing::get};
use serde::Deserialize;

use super::{escape_html, simple_url_encode};
use crate::occurrence::{
    MODEL_WEEKS, OccurrenceReport, Selected, Selection, Unavailable, Verdict, parse_count,
    parse_week, percent_text, select, sentence,
};
use crate::state::AppState;

/// Most species the lookup shows in full before asking for a narrower name.
const MOST_ANSWERS: usize = 8;

/// Species in the admitted list before "Show the next". The list is a browse aid
/// beneath the answer, not the answer: 100 rows ran to about 4,900 px on a phone
/// (one column, two lines a row) before the first control, and a reader looking for
/// one bird has the lookup above it. 25 is about 1,200 px there. The JSON API pages
/// by [`crate::occurrence::DEFAULT_LIMIT`]; this page's rows are heavier.
const LIST_PAGE: usize = 25;

/// The page's address.
pub const PATH: &str = "/species/occurrence";

/// Mount the page.
pub fn router() -> Router<AppState> {
    Router::new().route(PATH, get(occurrence_page))
}

/// Query for the page. Text throughout: a malformed value is explained on the
/// page, not answered with a bare `400`.
#[derive(Debug, Default, Deserialize)]
struct PageQuery {
    q: Option<String>,
    week: Option<String>,
    offset: Option<String>,
    /// `1` on the request "Show the next" makes through htmx: only the next rows
    /// are wanted, to be appended to the list already on the page.
    more: Option<String>,
    /// `1` when the operator asks to show every admitted species at once
    /// instead of paging by [`LIST_PAGE`].
    all: Option<String>,
    /// `near` to inspect held-back species closest to the threshold.
    view: Option<String>,
}

/// The twelve months, for the week selector.
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// What a week of the model's 48-week year is called in the selector: its
/// number, its month, and which of that month's four it is. The model's year is
/// four weeks to a month by construction, so this is the model's own arithmetic,
/// not a calendar's.
fn week_label(week: u32) -> String {
    let month = MONTHS[((week - 1) / 4) as usize];
    format!("Week {week} · {month}, week {}", (week - 1) % 4 + 1)
}

/// The same week in a sentence: "week 22 (the second week of June)".
fn week_prose(week: u32) -> String {
    const MONTHS_FULL: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    const ORDINALS: [&str; 4] = ["first", "second", "third", "fourth"];
    format!(
        "week {week} (the {} week of {})",
        ORDINALS[((week - 1) % 4) as usize],
        MONTHS_FULL[((week - 1) / 4) as usize]
    )
}

/// The `<select>` of weeks, `current` and `chosen` marked.
fn week_select(chosen: u32, current: u32) -> String {
    let mut out = String::from(r#"<select id="occ-week" name="week">"#);
    for week in 1..=MODEL_WEEKS {
        let selected = if week == chosen { " selected" } else { "" };
        let now = if week == current { " (this week)" } else { "" };
        let _ = write!(
            out,
            r#"<option value="{week}"{selected}>{}{now}</option>"#,
            week_label(week)
        );
    }
    out.push_str("</select>");
    out
}

async fn occurrence_page(
    State(state): State<AppState>,
    Query(params): Query<PageQuery>,
    headers: HeaderMap,
) -> Response {
    let current = crate::routes::species::current_model_week();
    let mut notes: Vec<String> = Vec::new();
    let week = match parse_week(params.week.as_deref()) {
        Ok(w) => w.unwrap_or(current),
        Err(e) => {
            notes.push(e);
            current
        }
    };
    let offset = match parse_count("offset", params.offset.as_deref(), 0, usize::MAX) {
        Ok(n) => n.unwrap_or(0),
        Err(e) => {
            notes.push(e);
            0
        }
    };
    let query = params
        .q
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_owned);

    // "Show the next" through htmx asks for the following rows alone, to be appended
    // to the list already on the page. Without script the same link is a link, and
    // `more` alone (no htmx header) is just a page at that offset.
    let rows_only = params.more.as_deref() == Some("1") && headers.contains_key("hx-request");
    let show_all = params.all.as_deref() == Some("1");
    let show_near = params.view.as_deref() == Some("near");

    let body = match state.occurrence_source() {
        None => unavailable_card(
            "No range filter to ask",
            "This process is not running the detection daemon, so there is no range filter to ask.",
        ),
        Some(source) => {
            let (report, may_manage) = state
                .run_blocking(move |state| (source.report(week), open_station(state)))
                .await;
            let may_manage = may_manage || crate::session::looks_signed_in(&headers);
            match report {
                Err(reason) => unavailable_for(&reason),
                Ok(report) => {
                    let names = state.names_handle();
                    if rows_only {
                        return Html(admitted_more(&report, query.as_deref(), offset, &names))
                            .into_response();
                    }
                    let also: std::collections::HashSet<String> =
                        super::name_search::also_species(&names, query.as_deref())
                            .into_iter()
                            .collect();
                    results(
                        &report,
                        &PageView {
                            query: query.as_deref(),
                            offset,
                            show_all,
                            show_near,
                            may_manage,
                        },
                        &names,
                        &also,
                        &notes,
                    )
                }
            }
        }
    };

    if rows_only {
        // The filter could not answer: the list stays as it is, and the slot that
        // held the control says why there is no more.
        return Html(format!(
            r#"<div class="occ-more" id="occ-more" hx-swap-oob="true">{}</div>"#,
            r#"<p class="bnb-meta" role="status">The range filter could not be asked just now. Reload the page to try again.</p>"#
        ))
        .into_response();
    }

    let form = lookup_form(query.as_deref(), week, current);
    let content = format!(
        r#"<div class="page-head" data-screen-label="Range head">
  <div>
    <div class="bnb-eyebrow"><a href="/species">Species</a></div>
    <h1 class="display sp-h1">Why isn't a bird heard here?</h1>
    <p class="bnb-meta sp-lede">The station asks a range model which birds occur around where it is in each week of the year, and holds back any it scores below a threshold. Type a bird's name to see where it stands.</p>
  </div>
</div>
{form}
{body}"#
    );
    super::render_page_for_request(
        "Why isn't a bird heard here?",
        &content,
        "species",
        &headers,
    )
    .into_response()
}

/// The lookup form: a GET, so every answer is a link that can be shared.
fn lookup_form(query: Option<&str>, week: u32, current: u32) -> String {
    let value = query.map_or_default(escape_html);
    let weeks = week_select(week, current);
    format!(
        r#"<form class="occ-form" method="get" action="{PATH}" role="search" aria-label="Look up a bird">
  <div class="occ-field occ-grow"><label for="occ-q">Bird</label><input id="occ-q" type="search" name="q" value="{value}" placeholder="Common or scientific name" autocomplete="off"></div>
  <div class="occ-field"><label for="occ-week">Week of the year</label>{weeks}</div>
  <button class="bnb-btn primary" type="submit">Look up</button>
</form>"#
    )
}

/// A card that says why there is nothing to list.
fn unavailable_card(title: &str, why: &str) -> String {
    format!(
        r#"<section class="bnb-card pad occ-card" aria-labelledby="occ-none-h">
  <h2 class="occ-h" id="occ-none-h">{}</h2>
  <p class="bnb-meta">{}</p>
</section>"#,
        escape_html(title),
        escape_html(why)
    )
}

/// The card for each reason the filter cannot be read.
fn unavailable_for(reason: &Unavailable) -> String {
    match reason {
        Unavailable::NoLocation => unavailable_card(
            "This station has no location",
            "The range model is asked about a place, and this station has no latitude and longitude, so the filter is not removing any bird for being out of range. Set the location in Settings and restart the station, and this page will say what the filter does there.",
        ),
        Unavailable::NoModel => unavailable_card(
            "The range filter is off",
            "No range model is loaded, so the station does not filter species by where it is: every bird the classifier knows is a candidate, wherever it is. A bird that is never heard is not being held back by location. Installing the range model turns the filter on.",
        ),
        Unavailable::Failed(detail) => {
            tracing::error!(error = %detail, "the range model could not be run for the occurrence page");
            unavailable_card(
                "The range model could not be run",
                "The model file is there but would not give an answer. The station's log has the reason.",
            )
        }
    }
}

/// View options resolved from the query string and session state for [`results`].
struct PageView<'a> {
    query: Option<&'a str>,
    offset: usize,
    show_all: bool,
    show_near: bool,
    may_manage: bool,
}

/// The answer and the list, for a report that exists. `view.may_manage`: the
/// reader can change the station's species lists (see [`allow_link`]).
fn results(
    report: &OccurrenceReport,
    view: &PageView<'_>,
    names: &birdnet_core::i18n::NameLocalizer,
    also: &std::collections::HashSet<String>,
    notes: &[String],
) -> String {
    let query = view.query;
    let offset = view.offset;
    let show_all = view.show_all;
    let show_near = view.show_near;
    let may_manage = view.may_manage;
    let mut out = String::new();
    for note in notes {
        let _ = write!(
            out,
            r#"<p class="bnb-meta occ-note" role="status">{}</p>"#,
            escape_html(note)
        );
    }
    let threshold = percent_text(report.threshold);
    let place = format!(
        "{:.1}°{}, {:.1}°{}",
        report.latitude.abs(),
        if report.latitude < 0.0 { "S" } else { "N" },
        report.longitude.abs(),
        if report.longitude < 0.0 { "W" } else { "E" },
    );
    let _ = write!(
        out,
        r#"<p class="bnb-meta occ-basis">Around {place} in {week}, the range model scores {scored} species. This station admits a species when the model gives it {threshold} or more (or you have put it on the Always allowed list) and your include and exclude lists allow it.</p>"#,
        week = week_prose(report.week),
        scored = crate::routes::pages::group_thousands(
            i64::try_from(report.species.len()).unwrap_or(i64::MAX)
        ),
    );

    if let Some(q) = query {
        let picked = select(
            report,
            &Selection {
                q: Some(q.to_owned()),
                admitted: None,
            },
            also,
        );
        let _ = write!(
            out,
            r#"<section class="occ-answer" aria-labelledby="occ-answer-h"><h2 class="occ-h" id="occ-answer-h">“{}”</h2>"#,
            escape_html(q)
        );
        if picked.species.is_empty() {
            let _ = write!(
                out,
                r#"<div class="empty-state"><p class="display es-h">No bird by that name.</p><p class="bnb-meta es-sub">The range model scores no species whose common or scientific name contains “{}”. Try a shorter piece of the name, or the scientific name.</p></div>"#,
                escape_html(q)
            );
        } else {
            for score in picked.species.iter().take(MOST_ANSWERS) {
                out.push_str(&answer_card(score, report, names, may_manage));
            }
            if picked.matched > MOST_ANSWERS {
                let _ = write!(
                    out,
                    r#"<p class="bnb-meta">{} more species match; type more of the name to narrow it.</p>"#,
                    picked.matched - MOST_ANSWERS
                );
            }
        }
        out.push_str("</section>");
    }

    if show_near {
        out.push_str(&near_threshold_list(report, query, names));
    } else {
        out.push_str(&admitted_list(report, query, offset, show_all, names));
    }
    out
}

/// One species' answer: its names, whether it is allowed, and why, in a sentence; and, for a
/// reader who can change the lists, the way to the one that would let it in.
fn answer_card(
    score: &birdnet_core::inference::species_filter::OccurrenceScore,
    report: &OccurrenceReport,
    names: &birdnet_core::i18n::NameLocalizer,
    may_manage: bool,
) -> String {
    let verdict = Verdict::of(score, report.threshold);
    let (pill, pill_class) = if verdict.is_admitted() {
        ("Allowed", "bnb-pill moss")
    } else {
        ("Held back", "bnb-pill dawn")
    };
    format!(
        r#"<article class="bnb-card pad occ-card">
  <div class="occ-card-head"><h3 class="occ-name">{name}</h3><span class="{pill_class}">{pill}</span></div>
  <p class="bnb-meta occ-sci"><i>{sci}</i></p>
  <p class="occ-why">{why}</p>
  <dl class="occ-facts"><div><dt>Range model, this week</dt><dd>{chance}</dd></div><div><dt>Station admits at</dt><dd>{threshold}</dd></div></dl>{allow}
</article>"#,
        name = escape_html(names.name(&score.scientific_name, &score.common_name)),
        sci = escape_html(&score.scientific_name),
        why = escape_html(&sentence(score, report)),
        chance = percent_text(score.probability),
        threshold = percent_text(report.threshold),
        allow = allow_link(score, report, names, may_manage),
    )
}

/// Whether anyone who reaches this station may change its species lists: it has no admin
/// password, so its owner never signs in. Blocking (it reads the accounts table).
fn open_station(state: &AppState) -> bool {
    !crate::auth_middleware::admin_password_configured(state)
}

/// A link to the Always allowed list on the Capture tab with this species filled in, where that
/// list is the answer: a bird the range model holds back (the list does not override the include
/// and exclude lists, so it is not offered for a bird they keep out). Only for a reader who can
/// change the list. A link and not a button: the change is made on the page that says what the
/// list does and lets it be undone (UIR-37).
fn allow_link(
    score: &birdnet_core::inference::species_filter::OccurrenceScore,
    report: &OccurrenceReport,
    names: &birdnet_core::i18n::NameLocalizer,
    may_manage: bool,
) -> String {
    if !may_manage || Verdict::of(score, report.threshold) != Verdict::HeldBackByRange {
        return String::new();
    }
    format!(
        r#"
  <p class="occ-allow"><a href="/station/capture?allow={}#species">Let {} in anyway: add it to the Always allowed list →</a></p>"#,
        simple_url_encode(&score.scientific_name),
        escape_html(names.name(&score.scientific_name, &score.common_name)),
    )
}

/// The range filter's score for one species this week, by common or scientific name, and the
/// report it is from; `None` where the filter cannot answer or does not score the species.
///
/// Blocking (it may run the model): call it from `run_blocking`.
fn score_for(
    state: &AppState,
    name: &str,
) -> Option<(
    birdnet_core::inference::species_filter::OccurrenceScore,
    std::sync::Arc<OccurrenceReport>,
)> {
    let source = state.occurrence_source()?;
    let report = source
        .report(crate::routes::species::current_model_week())
        .ok()?;
    let wanted = name.trim().to_lowercase();
    let score = report
        .species
        .iter()
        .find(|s| {
            s.common_name.to_lowercase() == wanted || s.scientific_name.to_lowercase() == wanted
        })?
        .clone();
    Some((score, report))
}

/// The panel a species page is for a bird this station has no record of: that it has not been
/// heard, said once, with the range filter's answer for this week where the filter scores it,
/// and the way to the Always allowed list where that is the answer (UIR-26). Where the filter
/// cannot say, the panel claims nothing about why.
///
/// Blocking (it may run the model and reads the accounts table): call it from `run_blocking`.
pub fn unheard_panel(state: &AppState, name: &str, signed_in: bool, shown: &str) -> String {
    let names = state.names_handle();
    let may_manage = signed_in || open_station(state);
    let answer = score_for(state, name).map_or_else(
        || {
            format!(
                r#"<p class="bnb-meta">The range filter has no answer for it this week: see <a href="{PATH}?q={}">why a bird is not heard here</a>.</p>"#,
                simple_url_encode(name)
            )
        },
        |(score, report)| {
            format!(
                r#"<p class="occ-why">{why} <a href="{PATH}?q={q}">How the range filter decides</a>.</p>{allow}"#,
                why = escape_html(&sentence(&score, &report)),
                allow = allow_link(&score, &report, &names, may_manage),
                q = simple_url_encode(&score.scientific_name),
            )
        },
    );
    format!(
        r#"<section class="bnb-card pad sd-unheard" aria-labelledby="sd-unheard-h">
  <h2 class="sh-h" id="sd-unheard-h">Not heard here yet</h2>
  <p class="sd-unheard-lede">This station has no detection of {}.</p>
  {answer}
</section>"#,
        escape_html(shown)
    )
}

/// The species the station admits this week, most likely first.
fn admitted_selection(report: &OccurrenceReport) -> Selected<'_> {
    select(
        report,
        &Selection {
            q: None,
            admitted: Some(true),
        },
        &std::collections::HashSet::new(),
    )
}

/// Held-back species closest to the station's range threshold, most likely
/// first, capped to keep the view scannable. Only range-held species with a
/// non-trivial probability (`>= max(10% of threshold, 0.001)`) are included so
/// near-zero vagrants do not crowd out genuine borderline candidates.
const NEAR_THRESHOLD_LIMIT: usize = 50;

fn near_threshold_species(
    report: &OccurrenceReport,
) -> Vec<&birdnet_core::inference::species_filter::OccurrenceScore> {
    let floor = (report.threshold * 0.1).max(0.001);
    let mut near: Vec<_> = report
        .species
        .iter()
        .filter(|s| {
            Verdict::of(s, report.threshold) == Verdict::HeldBackByRange && s.probability >= floor
        })
        .collect();
    near.sort_by(|a, b| {
        b.probability
            .total_cmp(&a.probability)
            .then_with(|| a.scientific_name.cmp(&b.scientific_name))
    });
    near.truncate(NEAR_THRESHOLD_LIMIT);
    near
}

/// The rows `offset..offset + limit` of the admitted list, as `<li>`s.
fn admitted_rows(
    picked: &Selected<'_>,
    offset: usize,
    limit: Option<usize>,
    names: &birdnet_core::i18n::NameLocalizer,
) -> String {
    let mut out = String::new();
    let iter = picked.species.iter().skip(offset);
    let slice: Vec<_> = match limit {
        Some(n) => iter.take(n).collect(),
        None => iter.collect(),
    };
    for score in slice {
        let _ = write!(
            out,
            r#"<li><span class="occ-li-name">{name}<span class="bnb-meta"> <i>{sci}</i></span></span><span class="bnb-meta occ-li-pct">{pct}</span></li>"#,
            name = escape_html(names.name(&score.scientific_name, &score.common_name)),
            sci = escape_html(&score.scientific_name),
            pct = percent_text(score.probability),
        );
    }
    out
}

/// Format the visible range summary (`Showing 1–25 of 137`).
fn showing_range_text(from: usize, to: usize, matched: usize) -> String {
    format!(
        "Showing {}–{} of {}",
        crate::routes::pages::group_thousands(i64::try_from(from).unwrap_or(i64::MAX)),
        crate::routes::pages::group_thousands(i64::try_from(to).unwrap_or(i64::MAX)),
        crate::routes::pages::group_thousands(i64::try_from(matched).unwrap_or(i64::MAX)),
    )
}

/// The "Show the next" control for the page after `offset`, inside the slot htmx
/// swaps (`oob` adds the attribute that makes the slot an out-of-band swap in a
/// fragment). Empty when the list is at its end.
///
/// A plain link to the next page of rows, so that without script it works as a
/// link; htmx asks for the rows alone and appends them to the list in place. The
/// link keeps one `id` from page to page: htmx puts keyboard focus back on the
/// element with the id it left, so pressing it again from the keyboard works.
fn more_control(
    week: u32,
    query: Option<&str>,
    offset: usize,
    matched: usize,
    oob: bool,
) -> String {
    let shown_to = offset.saturating_add(LIST_PAGE);
    let link = if shown_to < matched {
        let remaining = matched - shown_to;
        let next_step = remaining.min(LIST_PAGE);
        let q = query.map_or_default(|q| format!("&amp;q={}", simple_url_encode(q)));
        let label = if remaining > next_step {
            format!("Show the next {next_step} ({remaining} remaining)")
        } else {
            format!("Show the next {next_step}")
        };
        let all_count =
            crate::routes::pages::group_thousands(i64::try_from(matched).unwrap_or(i64::MAX));
        format!(
            r##"<p class="occ-more-actions"><a class="bnb-btn" id="occ-more-link" href="{PATH}?week={week}{q}&amp;offset={shown_to}#occ-admitted-h" hx-get="{PATH}?week={week}{q}&amp;offset={shown_to}&amp;more=1" hx-target="#occ-list" hx-swap="beforeend" hx-push-url="false">{label}</a> <a class="bnb-btn ghost" href="{PATH}?week={week}{q}&amp;all=1#occ-admitted-h">Show all {all_count}</a></p>"##
        )
    } else {
        String::new()
    };
    format!(
        r#"<div class="occ-more" id="occ-more"{oob}>{link}</div>"#,
        oob = if oob { r#" hx-swap-oob="true""# } else { "" },
    )
}

/// What htmx appends when "Show the next" is pressed: the rows, the control for
/// the page after them (swapped into its slot), the visible range count, and
/// the count for a screen reader (swapped into the page's status region, which
/// is why it is not a region of its own: a live region that is replaced is not
/// announced).
fn admitted_more(
    report: &OccurrenceReport,
    query: Option<&str>,
    offset: usize,
    names: &birdnet_core::i18n::NameLocalizer,
) -> String {
    let picked = admitted_selection(report);
    let shown_to = offset.saturating_add(LIST_PAGE).min(picked.matched);
    let visible_showing = if picked.matched == 0 {
        String::new()
    } else {
        format!(
            r#"<p class="bnb-meta occ-showing" id="occ-showing" hx-swap-oob="true">{}</p>"#,
            showing_range_text(1, shown_to, picked.matched),
        )
    };
    format!(
        r#"{rows}{more}{visible_showing}<span hx-swap-oob="innerHTML:#occ-status">Showing {shown_to} of {matched}.</span>"#,
        rows = admitted_rows(&picked, offset, Some(LIST_PAGE), names),
        more = more_control(report.week, query, offset, picked.matched, true),
        matched = picked.matched,
    )
}

/// The species the station admits, a page at a time (or all at once when `show_all` is set).
fn admitted_list(
    report: &OccurrenceReport,
    query: Option<&str>,
    offset: usize,
    show_all: bool,
    names: &birdnet_core::i18n::NameLocalizer,
) -> String {
    let picked = admitted_selection(report);
    let q = query.map_or_default(|q| format!("&amp;q={}", simple_url_encode(q)));
    let near_count = near_threshold_species(report).len();
    let near_link = if near_count > 0 {
        format!(
            r#" · <a href="{PATH}?week={week}{q}&amp;view=near#occ-near-h">Near threshold ({near_count} held back)</a>"#,
            week = report.week,
        )
    } else {
        String::new()
    };
    let mut out = format!(
        r#"<section class="occ-admitted" aria-labelledby="occ-admitted-h"><h2 class="occ-h" id="occ-admitted-h">Birds this station admits in {}</h2><p class="bnb-meta occ-count">{} of the {} species the range model scores.{near_link}</p>"#,
        week_prose(report.week),
        crate::routes::pages::group_thousands(i64::try_from(picked.matched).unwrap_or(i64::MAX)),
        crate::routes::pages::group_thousands(
            i64::try_from(report.species.len()).unwrap_or(i64::MAX)
        ),
    );
    if picked.species.is_empty() {
        out.push_str(
            r#"<div class="empty-state"><p class="display es-h">The filter admits no species this week.</p><p class="bnb-meta es-sub">Every bird the model scores is under the threshold, so the station records nothing. The threshold is Species Frequency Threshold in Settings; lowering it admits more.</p></div></section>"#,
        );
        return out;
    }
    if show_all {
        let showing = showing_range_text(1, picked.matched, picked.matched);
        let _ = write!(
            out,
            r#"<p class="bnb-meta occ-showing" id="occ-showing">{showing} · <a href="{PATH}?week={week}{q}#occ-admitted-h">Page by {LIST_PAGE}</a></p><ul class="occ-list" id="occ-list">{rows}</ul><p class="sr-only" id="occ-status" role="status"></p>"#,
            week = report.week,
            rows = admitted_rows(&picked, 0, None, names),
        );
        out.push_str("</section>");
        return out;
    }
    if offset >= picked.matched {
        let _ = write!(
            out,
            r#"<p class="bnb-meta occ-showing" id="occ-showing">No more species at this offset. <a href="{PATH}?week={week}{q}#occ-admitted-h">Back to the start</a></p></section>"#,
            week = report.week,
        );
        return out;
    }
    let shown_from = offset.saturating_add(1);
    let shown_to = offset.saturating_add(LIST_PAGE).min(picked.matched);
    let showing = showing_range_text(shown_from, shown_to, picked.matched);
    let _ = write!(
        out,
        r#"<p class="bnb-meta occ-showing" id="occ-showing">{showing}</p><ul class="occ-list" id="occ-list">{rows}</ul>{more}<p class="sr-only" id="occ-status" role="status"></p>"#,
        rows = admitted_rows(&picked, offset, Some(LIST_PAGE), names),
        more = more_control(report.week, query, offset, picked.matched, false),
    );
    out.push_str("</section>");
    out
}

/// Borderline species held back just below the range threshold (`?view=near`).
fn near_threshold_list(
    report: &OccurrenceReport,
    query: Option<&str>,
    names: &birdnet_core::i18n::NameLocalizer,
) -> String {
    let q = query.map_or_default(|q| format!("&amp;q={}", simple_url_encode(q)));
    let near = near_threshold_species(report);
    let threshold = percent_text(report.threshold);
    let mut out = format!(
        r#"<section class="occ-near" aria-labelledby="occ-near-h"><h2 class="occ-h" id="occ-near-h">Near-threshold species held back in {}</h2><p class="bnb-meta occ-count">Up to {NEAR_THRESHOLD_LIMIT} range-filtered species scoring closest below {threshold}. <a href="{PATH}?week={week}{q}#occ-admitted-h">Back to admitted species</a></p>"#,
        week_prose(report.week),
        week = report.week,
    );
    if near.is_empty() {
        out.push_str(
            r#"<div class="empty-state"><p class="display es-h">No near-threshold species this week.</p><p class="bnb-meta es-sub">No held-back species scored close to the station's threshold.</p></div></section>"#,
        );
        return out;
    }
    out.push_str(r#"<ul class="occ-list" id="occ-near-list">"#);
    for score in near {
        let _ = write!(
            out,
            r#"<li><span class="occ-near-name"><a href="{PATH}?week={week}&amp;q={sci_q}">{name}</a><span class="bnb-meta"> <i>{sci}</i></span></span><span class="bnb-meta occ-li-pct">{pct}</span></li>"#,
            week = report.week,
            sci_q = simple_url_encode(&score.scientific_name),
            name = escape_html(names.name(&score.scientific_name, &score.common_name)),
            sci = escape_html(&score.scientific_name),
            pct = percent_text(score.probability),
        );
    }
    out.push_str("</ul></section>");
    out
}

/// A pill linking a species page to its range answer, when the filter would
/// hold the species back this week; empty when it would not, or cannot say.
///
/// Blocking (it may run the model): call it from `run_blocking`.
pub fn held_back_pill(state: &AppState, common_name: &str) -> String {
    let Some((score, report)) = score_for(state, common_name) else {
        return String::new();
    };
    if Verdict::of(&score, report.threshold).is_admitted() {
        return String::new();
    }
    format!(
        r#"<a class="bnb-pill dawn" href="{PATH}?q={}">The range filter holds this species back this week. Why?</a>"#,
        simple_url_encode(&score.scientific_name)
    )
}
