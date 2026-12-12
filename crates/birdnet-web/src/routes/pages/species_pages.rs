//! Species list page, species detail page, and all species HTMX partials.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Html;
use axum::{Router, routing::get};
use serde::Deserialize;

use super::atoms::{avatar, conf_bar, conf_pill, sparkline, species_code, species_color};
use super::charts::{render_daily_chart_pair, render_hourly_chart};
use super::{SPECIES_DETAIL_HTML, escape_html, simple_url_encode};
use crate::state::AppState;

#[derive(Deserialize)]
pub(super) struct SpeciesQuery {
    pub name: Option<String>,
}

/// The Species home query: which view, plus the List/Photos filter + search.
#[derive(Debug, Default, Deserialize)]
pub(super) struct HomeParams {
    view: Option<String>,
    filter: Option<String>,
    q: Option<String>,
    /// Which taxonomic rank `taxon` names: `class`, `order` or `genus`.
    rank: Option<String>,
    /// The value at that rank, e.g. `Piciformes`. Ignored without a `rank`.
    taxon: Option<String>,
}

/// The taxonomic ranks the species pages can browse by (`G-15`).
///
/// Three, and deliberately not four: the classifier's label file states a
/// class and an order and nothing between them, so there is no family to
/// browse. See [`birdnet_web::state::Taxon`](crate::state::Taxon).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rank {
    /// `Aves`, `Insecta`, … — what tells a bird from a bush-cricket.
    Class,
    /// `Piciformes`, `Strigiformes`, … — from the label file's column.
    Order,
    /// The first word of the binomial.
    Genus,
}

impl Rank {
    /// The rank named by a query parameter, or `None` for anything else.
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "class" => Some(Self::Class),
            "order" => Some(Self::Order),
            "genus" => Some(Self::Genus),
            _ => None,
        }
    }

    /// The query-parameter spelling, which is also the URL's.
    const fn key(self) -> &'static str {
        match self {
            Self::Class => "class",
            Self::Order => "order",
            Self::Genus => "genus",
        }
    }

    /// This rank's value for a species, if the station has its taxonomy.
    fn of(self, taxon: &crate::state::Taxon) -> Option<&str> {
        match self {
            Self::Class => taxon.class.as_deref(),
            Self::Order => taxon.order.as_deref(),
            Self::Genus => taxon.genus.as_deref(),
        }
    }
}

/// A chosen `rank = value` pair, e.g. order = Piciformes.
#[derive(Debug, Clone)]
pub(super) struct TaxonFilter {
    rank: Rank,
    value: String,
}

impl TaxonFilter {
    /// Read one out of the query string. Both halves are required, and an
    /// unknown rank name is no filter rather than an empty page.
    fn from_params(params: &HomeParams) -> Option<Self> {
        let rank = Rank::parse(params.rank.as_deref()?.trim())?;
        let value = params.taxon.as_deref()?.trim();
        (!value.is_empty()).then(|| Self {
            rank,
            value: value.to_owned(),
        })
    }

    /// Whether a species sits at this rank and value.
    ///
    /// A species the station has no taxonomy for does **not** match. That is
    /// the honest answer — nothing says it belongs — and it is why the chips
    /// are built from the species that do have one, so a chip always leads
    /// somewhere.
    fn admits(&self, state: &AppState, scientific_name: &str) -> bool {
        state
            .taxon(scientific_name)
            .and_then(|t| self.rank.of(t))
            .is_some_and(|v| v.eq_ignore_ascii_case(&self.value))
    }

    /// The `&rank=…&taxon=…` tail for a link that keeps this filter.
    fn query_tail(&self) -> String {
        format!(
            "&amp;rank={}&amp;taxon={}",
            self.rank.key(),
            simple_url_encode(&self.value)
        )
    }
}

/// Mount the species list, species detail, and HTMX partial routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/species", get(species_page))
        .route("/species/detail", get(species_detail_page))
        .route("/pages/species-summary", get(species_summary_partial))
        .route("/pages/species-hourly", get(species_hourly_partial))
        .route("/pages/species-detections", get(species_detections_partial))
        .route("/pages/species-daily", get(species_daily_partial))
        .route("/pages/species-year", get(species_year_partial))
        .route("/pages/species-info", get(species_info_partial))
        .route("/pages/species-companions", get(species_companions_partial))
        .route(
            "/pages/species-vocal-types",
            get(super::acoustic_discovery::species_vocal_types_partial),
        )
        .route("/pages/species-hero", get(species_hero_partial))
        .route("/pages/species-status", get(species_status_partial))
}

/// The Species home (`/species?view=list|photos|lifelist|wildlife`).
///
/// Folds the four species surfaces — `/species` (List), `/gallery` (Photos),
/// `/life-list` (Life list), and `/wildlife` (Other wildlife beyond birds) —
/// into one home with a view switcher, filter chips and search. `/gallery`,
/// `/life-list`, and `/wildlife` permanently redirect here (see
/// [`crate::routes::redirects`]).
async fn species_page(
    State(state): State<AppState>,
    Query(params): Query<HomeParams>,
    headers: HeaderMap,
) -> Html<String> {
    let view = match params.view.as_deref() {
        Some("photos") => "photos",
        Some("lifelist") => "lifelist",
        Some("wildlife") => "wildlife",
        _ => "list",
    };
    // The Life list and Other wildlife views answer their own questions, so the
    // List/Photos "This week" filter chip does not apply there.
    let filter = if params.filter.as_deref() == Some("week") {
        "week"
    } else {
        "all"
    };
    let search = params
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // The Life list counts every species ever; Wildlife groups non-bird taxa
    // by class itself.
    let taxon = (!matches!(view, "lifelist" | "wildlife"))
        .then(|| TaxonFilter::from_params(&params))
        .flatten();

    let st = state.clone();
    let s2 = search.clone();
    let t2 = taxon.clone();
    let body = tokio::task::spawn_blocking(move || match view {
        "photos" => photos_view(&st, filter, s2.as_deref(), t2.as_ref()),
        "lifelist" => lifelist_view(&st),
        "wildlife" => wildlife_view(&st),
        _ => list_view(&st, filter, s2.as_deref(), t2.as_ref()),
    })
    .await
    .unwrap_or_default();

    let head = if view == "wildlife" {
        super::frame::page_head(&super::frame::Head {
            eyebrow: "Species",
            help: &super::help::help_link(super::help::Topic::Species),
            title: "Beyond <em>birds</em>",
            lead: "Amphibians, insects, mammals, and other vocal wildlife your station has heard.",
            lede: "Grouped by taxonomic class with photographs, scientific names, and iNaturalist and GBIF references — kept distinct from your bird counts.",
            aside: r#"<a class="bnb-btn" href="/species?view=list">All species</a>"#,
        })
    } else {
        super::frame::page_head(&super::frame::Head {
            eyebrow: "Species",
            help: &super::help::help_link(super::help::Topic::Species),
            title: "Who you've <em>heard</em>",
            lead: "Every species your station has identified.",
            lede: "Browse the list, photos, your growing life list, or other vocal wildlife beyond birds.",
            aside: r#"<a class="bnb-btn" href="/species/occurrence">Why isn't a bird heard here?</a>"#,
        })
    };
    let content = format!(
        "{head}{controls}{body}",
        controls = controls(view, filter, search.as_deref(), taxon.as_ref())
    );
    let page_title = if view == "wildlife" {
        "Wildlife"
    } else {
        "Species"
    };
    super::render_page_for_request(page_title, &content, "species", &headers)
}

/// The four Species views, in switcher order: `(key, glyph + label)`.
const VIEWS: &[(&str, &str)] = &[
    ("list", "▤ List"),
    ("photos", "▦ Photos"),
    ("lifelist", "✦ Life list"),
    ("wildlife", "❖ Wildlife"),
];

/// Plain-English plural label, singular badge, and ecological summary for a
/// biological taxonomic class reported by the classifier CSV (`Aves`,
/// `Amphibia`, `Insecta`, `Mammalia`, `Reptilia`, …). Never invents classes the
/// station has not detected.
fn class_display(raw: &str) -> (&str, &str, &'static str) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "aves" => (
            "Birds",
            "Bird",
            "Songbirds, raptors, waterfowl, and other avian species.",
        ),
        "amphibia" => (
            "Amphibians",
            "Amphibian",
            "Frogs, toads, and treefrogs detected by their breeding and nocturnal calls.",
        ),
        "insecta" => (
            "Insects",
            "Insect",
            "Cicadas, crickets, katydids, and grasshoppers identified by acoustic stridulation.",
        ),
        "mammalia" => (
            "Mammals",
            "Mammal",
            "Bats, squirrels, canids, deer, and other vocal mammals.",
        ),
        "reptilia" => (
            "Reptiles",
            "Reptile",
            "Vocal reptiles identified by the active classifier.",
        ),
        _ => (
            raw.trim(),
            raw.trim(),
            "Other vocal wildlife reported by the active classifier.",
        ),
    }
}

/// Whether `scientific_name` is a non-bird biological animal according to the
/// loaded classifier taxonomy (e.g. `Amphibia`, `Insecta`, `Mammalia`,
/// `Reptilia`), excluding `Aves` and non-animal sound groups (`Anthropogenic`,
/// `Geophony`, `Music`). Stations with no taxonomy metadata treat detections
/// as birds rather than guessing.
fn non_bird_class<'a>(state: &'a AppState, scientific_name: &str) -> Option<&'a str> {
    let class = state.taxon(scientific_name)?.class.as_deref()?.trim();
    if class.is_empty()
        || class.eq_ignore_ascii_case("Aves")
        || birdnet_core::detection::sound_class::is_non_animal_taxon_group(Some(class))
    {
        return None;
    }
    Some(class)
}

/// The List/Photos filter chips. Per-species "rare"/"migratory" metadata has no
/// honest source today (the station records detections, not range/status), so
/// only the two real chips ship; the rest are deferred (Wave D).
const FILTERS: &[(&str, &str)] = &[("all", "All"), ("week", "This week")];

/// The controls row: view switcher (`sp-seg`) · filter chips (`sp-chips`, List
/// and Photos only) · search (a GET form, so every view is bookmarkable).
fn controls(view: &str, filter: &str, search: Option<&str>, taxon: Option<&TaxonFilter>) -> String {
    // A labelled group of navigation links (each loads a full page), with
    // aria-current marking the active view — not an ARIA tablist, which would
    // require role="tab" children and JS-controlled tabpanels.
    let mut seg = String::from(r#"<div class="sp-seg" role="group" aria-label="View">"#);
    for (key, label) in VIEWS {
        let active = if *key == view { " active" } else { "" };
        let cur = if *key == view {
            r#" aria-current="page""#
        } else {
            ""
        };
        let tail = if matches!(*key, "lifelist" | "wildlife") {
            String::new()
        } else {
            taxon.map_or_default(TaxonFilter::query_tail)
        };
        let _ = write!(
            seg,
            r#"<a class="sp-seg-link{active}" href="/species?view={key}{tail}"{cur}>{label}</a>"#,
        );
    }
    seg.push_str("</div>");

    // The filter chips and search only make sense on the List/Photos grids.
    let (chips, search_form) = if matches!(view, "lifelist" | "wildlife") {
        (String::new(), String::new())
    } else {
        let mut c = String::from(r#"<div class="sp-chips">"#);
        for (key, label) in FILTERS {
            let active = if *key == filter { " active" } else { "" };
            let _ = write!(
                c,
                r#"<a class="sp-chip{active}" href="/species?view={view}&amp;filter={key}{tail}">{label}</a>"#,
                tail = taxon.map_or_default(TaxonFilter::query_tail),
            );
        }
        c.push_str("</div>");
        let val = search.map_or_default(escape_html);
        // The taxonomy filter rides along as hidden fields, or searching from
        // inside "only the woodpeckers" would quietly drop the woodpeckers.
        let keep = taxon.map_or_else(String::new, |t| {
            format!(
                r#"<input type="hidden" name="rank" value="{}"><input type="hidden" name="taxon" value="{}">"#,
                t.rank.key(),
                escape_html(&t.value),
            )
        });
        let form = format!(
            r#"<span class="sp-search"><span class="ico" aria-hidden="true">⌕</span><form method="get" action="/species" role="search" aria-label="Filter this species list"><input type="hidden" name="view" value="{view}"><input type="hidden" name="filter" value="{filter}">{keep}<input type="search" name="q" value="{val}" placeholder="Find a species…" aria-label="Find a species"></form></span>"#
        );
        (c, form)
    };
    format!(r#"<div class="sp-controls">{seg}{chips}{search_form}</div>"#)
}

/// How many order chips to offer before the row stops being browsable.
const MAX_ORDER_CHIPS: usize = 12;

/// Plain-English taxonomic class chips (`All wildlife`, `Birds`, `Amphibians`,
/// `Insects`, `Mammals`, …) built strictly from the biological classes this
/// station has actually detected.
///
/// BirdNET+ V3.0.1 ships a `taxon_group` column (`Aves`, `Amphibia`, `Insecta`,
/// `Mammalia`, `Reptilia`, …) with no `order` column, so class chips are the
/// primary way to separate birds from other vocal wildlife on V3.0.1 stations.
/// Empty when fewer than two biological classes are present (zero furniture on
/// bird-only stations).
fn class_chips(
    state: &AppState,
    species: &[birdnet_db::sqlite::SpeciesCount],
    view: &str,
    filter: &str,
    search: Option<&str>,
    active: Option<&TaxonFilter>,
) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for s in species {
        if let Some(class) = state
            .taxon(&s.sci_name)
            .and_then(|t| t.class.as_deref())
            .map(str::trim)
            .filter(|c| {
                !c.is_empty()
                    && !birdnet_core::detection::sound_class::is_non_animal_taxon_group(Some(c))
            })
        {
            *counts.entry(class).or_default() += 1;
        }
    }
    if counts.len() < 2 {
        return String::new();
    }
    // Birds first when present, then other classes by species count descending, then name.
    let mut ranked: Vec<(&str, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| {
        let a_bird = a.0.eq_ignore_ascii_case("Aves");
        let b_bird = b.0.eq_ignore_ascii_case("Aves");
        b_bird
            .cmp(&a_bird)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.cmp(b.0))
    });

    let keep = search.map_or_else(String::new, |q| format!("&amp;q={}", simple_url_encode(q)));
    let base = format!("/species?view={view}&amp;filter={filter}{keep}");
    let showing_all = active.is_none_or(|t| t.rank != Rank::Class);
    let mut out = format!(
        r#"<div class="sp-chips sp-class-chips" role="group" aria-label="Animal group"><a class="sp-chip{a}" href="{base}">All wildlife</a>"#,
        a = if showing_all { " active" } else { "" },
    );
    for (class, n) in ranked {
        let on =
            active.is_some_and(|t| t.rank == Rank::Class && t.value.eq_ignore_ascii_case(class));
        let (plural, _, _) = class_display(class);
        let _ = write!(
            out,
            r#"<a class="sp-chip{a}" href="{base}&amp;rank=class&amp;taxon={enc}">{label} <span class="bnb-meta">{n}</span></a>"#,
            a = if on { " active" } else { "" },
            enc = simple_url_encode(class),
            label = escape_html(plural),
        );
    }
    out.push_str("</div>");
    out
}

/// One chip per taxonomic order among the species on this page (`G-15`).
///
/// Built from *this station's* species rather than the classifier's 11 560, so
/// a garden with 40 birds gets a handful of orders and not 75 — and every chip
/// is guaranteed to lead somewhere, because the species behind it are the ones
/// counted. Ordered by species count, so the orders an operator actually has
/// come first, and capped at [`MAX_ORDER_CHIPS`].
///
/// Empty when fewer than two orders are represented, which covers both the
/// station with no classifier label file (no taxonomy at all, so no orders) and
/// the one whose species all sit in a single order — a chip row offering the
/// only choice there is is furniture, not navigation. A separate
/// `has_taxonomy()` early-out stood here until a mutation of it survived every
/// gate: this one already subsumes it.
///
/// Order and not family: see [`crate::state::Taxon`]. Genus is reachable from
/// each species' own detail page, where "the other *Dryobates* here" is the
/// question; 2 907 genera is not a chip row.
fn order_chips(
    state: &AppState,
    species: &[birdnet_db::sqlite::SpeciesCount],
    view: &str,
    filter: &str,
    search: Option<&str>,
    active: Option<&TaxonFilter>,
) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for s in species {
        if let Some(order) = state.taxon(&s.sci_name).and_then(|t| t.order.as_deref()) {
            *counts.entry(order).or_default() += 1;
        }
    }
    if counts.len() < 2 {
        return String::new();
    }
    // Count descending, then name, so the row is stable between requests.
    let mut ranked: Vec<(&str, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked.truncate(MAX_ORDER_CHIPS);

    let keep = search.map_or_else(String::new, |q| format!("&amp;q={}", simple_url_encode(q)));
    let base = format!("/species?view={view}&amp;filter={filter}{keep}");
    let showing_all = active.is_none_or(|t| t.rank != Rank::Order);
    let mut out = format!(
        r#"<div class="sp-chips" role="group" aria-label="Taxonomic order"><a class="sp-chip{a}" href="{base}">All orders</a>"#,
        a = if showing_all { " active" } else { "" },
    );
    for (order, n) in ranked {
        let on =
            active.is_some_and(|t| t.rank == Rank::Order && t.value.eq_ignore_ascii_case(order));
        let _ = write!(
            out,
            r#"<a class="sp-chip{a}" href="{base}&amp;rank=order&amp;taxon={enc}">{name} <span class="bnb-meta">{n}</span></a>"#,
            a = if on { " active" } else { "" },
            enc = simple_url_encode(order),
            name = escape_html(order),
        );
    }
    out.push_str("</div>");
    out
}

/// The **List** view: `sp-count` headline + the `sp-table` (rank · avatar ·
/// 14-day sparkline · count · Avg confidence), every row a link to its detail.
fn list_view(
    state: &AppState,
    filter: &str,
    search: Option<&str>,
    taxon: Option<&TaxonFilter>,
) -> String {
    // The two `unwrap_or_default`s this replaces turned a database error into
    // an empty species list, which `empty_note` then reports as "No species
    // match this filter yet." — the primary browse surface telling the operator
    // their filter matched nothing when the database is what failed. The
    // sparklines are decoration and keep their fallback: a missing sparkline
    // costs a picture, not a fact.
    let loaded = state.with_read_db(|conn| {
        let species = search.map_or_else(
            || birdnet_db::sqlite::top_species(conn, 500),
            |q| super::name_search::search_species(conn, state.names(), q, 500),
        )?;
        let sparks = birdnet_db::sqlite::species_sparklines(conn, 14).unwrap_or_default();
        let floor = super::confidence::station_floor_for(
            conn,
            state.classifier_setup().model_defaults().is_v301,
        );
        Ok::<_, birdnet_db::sqlite::DbError>((species, sparks, floor))
    });
    let (mut species, sparks, floor) = match loaded {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "species list: query failed");
            return super::error_states::could_not_load("your species list");
        }
    };
    // A sparkline is in the colour its species owns on the station, as on every chart.
    let slots = super::viz::kit::station_slots_or_neutral(state, "species list");
    if filter == "week" {
        species.retain(|s| active_this_week(sparks.get(&s.com_name)));
    }
    // Built before the filter narrows the list, so choosing a chip does not
    // make the other chips disappear.
    let c_chips = class_chips(state, &species, "list", filter, search, taxon);
    let o_chips = order_chips(state, &species, "list", filter, search, taxon);
    let chips = format!("{c_chips}{o_chips}");
    if let Some(t) = taxon {
        species.retain(|s| t.admits(state, &s.sci_name));
    }

    let total: i64 = species.iter().map(|s| s.count).sum();
    let mut rows = String::new();
    for (i, s) in species.iter().enumerate() {
        let color = slots.colour(&s.com_name);
        let spark = sparks
            .get(&s.com_name)
            .map_or_default(|d| sparkline(d, 84.0, 22.0, Some(&color)));
        let enc = simple_url_encode(&s.com_name);
        let shown = state.names().name(&s.sci_name, &s.com_name);
        let tag = non_bird_class(state, &s.sci_name).map_or_else(String::new, |cls| {
            let (_, singular, _) = class_display(cls);
            format!(
                r#"<span class="sp-taxon-tag">{}</span>"#,
                escape_html(singular)
            )
        });
        let _ = write!(
            rows,
            r#"<tr><td class="sp-rank">{rank}</td><td><a class="sp-cell" href="/species/detail?name={enc}"><span class="sp-cell-av">{av}</span><span class="sp-cell-tx"><span class="sp-nm-line"><span class="sp-nm">{name}</span>{tag}</span><span class="sp-sci">{sci}</span></span></a></td><td>{spark}</td><td class="sp-num">{count}</td><td>{conf}</td></tr>"#,
            rank = i + 1,
            av = avatar(&s.com_name, shown, &s.sci_name, ""),
            name = escape_html(shown),
            sci = escape_html(&s.sci_name),
            count = super::group_thousands(s.count),
            conf = conf_bar(s.avg_confidence, floor),
        );
    }

    let count_line = species_count_line(species.len(), filter, total);
    if species.is_empty() {
        let narrowed = search.is_some() || filter == "week" || taxon.is_some();
        return format!("{chips}{count_line}{}", empty_note(search, narrowed));
    }
    let legend = super::confidence::legend(floor);
    format!(
        r#"{chips}{count_line}<div class="bnb-card pad">{legend}<table class="sp-table" data-fits-phone><thead><tr><th class="sp-rank">#</th><th>Species</th><th>14-day</th><th>Detections</th><th>Avg confidence</th></tr></thead><tbody>{rows}</tbody></table></div>"#
    )
}

/// The **Photos** view: the gallery grid (`sp-grid` of `sp-photo-card`s) with
/// Wikipedia thumbnails over the gradient banding-code fallback.
fn photos_view(
    state: &AppState,
    filter: &str,
    search: Option<&str>,
    taxon: Option<&TaxonFilter>,
) -> String {
    // Same correction `list_view` carries, for the same reason: these two
    // `unwrap_or_default`s reported a database error as an empty gallery, which
    // `empty_note` then explains as "No species match this filter yet." — the
    // browse surface telling its reader their filter matched nothing when the
    // database is what failed. The sparklines stay defaulted: a missing
    // sparkline costs a picture, not a fact.
    let loaded = state.with_read_db(|conn| {
        let species = search.map_or_else(
            || birdnet_db::sqlite::top_species(conn, 200),
            |q| super::name_search::search_species(conn, state.names(), q, 200),
        )?;
        let sparks = birdnet_db::sqlite::species_sparklines(conn, 14).unwrap_or_default();
        Ok::<_, birdnet_db::sqlite::DbError>((species, sparks))
    });
    let (mut species, sparks) = match loaded {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "species photos: query failed");
            return super::error_states::could_not_load("your species list");
        }
    };
    if filter == "week" {
        species.retain(|s| active_this_week(sparks.get(&s.com_name)));
    }
    let c_chips = class_chips(state, &species, "photos", filter, search, taxon);
    let o_chips = order_chips(state, &species, "photos", filter, search, taxon);
    let chips = format!("{c_chips}{o_chips}");
    if let Some(t) = taxon {
        species.retain(|s| t.admits(state, &s.sci_name));
    }

    let mut cards = String::new();
    for s in &species {
        let color = species_color(&s.com_name);
        let code = species_code(&s.com_name);
        let enc = simple_url_encode(&s.com_name);
        let enc_sci = simple_url_encode(&s.sci_name);
        let shown = state.names().name(&s.sci_name, &s.com_name);
        let tag = non_bird_class(state, &s.sci_name).map_or_else(String::new, |cls| {
            let (_, singular, _) = class_display(cls);
            format!(
                r#"<span class="sp-taxon-tag">{}</span>"#,
                escape_html(singular)
            )
        });
        let _ = write!(
            cards,
            r#"<a class="sp-photo-card" href="/species/detail?name={enc}"><div class="bnb-card"><div class="bnb-photo sp-photo"><div class="ga-thumb-bg" data-style="background:color-mix(in oklab, {color} 15%, var(--surface))"><span class="display ga-code" data-style="--sp:{color}">{code}</span></div><img src="/api/v2/species/image/{enc_sci}/file" alt="{name}" loading="lazy" class="ga-img" data-hide-on-error></div><div class="sp-photo-meta"><div class="nm"><span>{name}</span>{tag}</div><div class="sub">{count} detections</div></div></div></a>"#,
            name = escape_html(shown),
            count = super::group_thousands(s.count),
        );
    }
    let count_line = format!(
        r#"<div class="sp-count"><b>{n}</b> species{wk} · click any card for the full detail</div>"#,
        n = species.len(),
        wk = if filter == "week" {
            " · active this week"
        } else {
            ""
        },
    );
    if species.is_empty() {
        let narrowed = search.is_some() || filter == "week" || taxon.is_some();
        return format!("{chips}{count_line}{}", empty_note(search, narrowed));
    }
    format!(r#"{chips}{count_line}<div class="sp-grid">{cards}</div>"#)
}

/// The **Life list** view: the big counters, the accumulation curve, and the
/// "New to the list" recent firsts. Every species the station has ever heard.
fn lifelist_view(state: &AppState) -> String {
    // The three big counters are this page's whole point, and a life list that
    // reads "0 species · 0 detections · 0 active days" is not an empty life
    // list — it is a lost one, shown to the person least able to shrug it off.
    let loaded = state.with_read_db(|conn| {
        let species_total = birdnet_db::sqlite::species_count(conn)?;
        let det_total = birdnet_db::sqlite::detection_count(conn)?;
        let active_days = birdnet_db::sqlite::distinct_detection_dates(conn)?.len();
        let first_seen = birdnet_db::sqlite::species_first_seen(conn)?;
        let points = accumulation_points(&first_seen);
        let new_count = new_this_year(&first_seen);
        // Most-recent firsts: scientific-name keyed first-seen, joined to common
        // names via the top-species list (which carries both).
        let all = birdnet_db::sqlite::top_species(conn, 10_000)?;
        // Every species with the day it was first heard: the timeline of firsts is made of these.
        let firsts: Vec<super::life_timeline::First> = all
            .iter()
            .filter_map(|s| {
                first_seen
                    .get(&s.sci_name)
                    .map(|d| super::life_timeline::First {
                        com: s.com_name.clone(),
                        sci: s.sci_name.clone(),
                        date: d.clone(),
                        count: s.count,
                    })
            })
            .collect();
        let mut named: Vec<(String, String, String)> = all
            .into_iter()
            .filter_map(|s| {
                first_seen
                    .get(&s.sci_name)
                    .map(|d| (s.com_name, s.sci_name, d.clone()))
            })
            .collect();
        named.sort_by(|a, b| b.2.cmp(&a.2));
        named.truncate(6);
        Ok::<_, birdnet_db::sqlite::DbError>((
            species_total,
            det_total,
            active_days,
            points,
            (new_count, named, firsts),
        ))
    });
    let (species_total, det_total, active_days, points, firsts) = match loaded {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "life list: query failed");
            return super::error_states::could_not_load("your life list");
        }
    };
    let (new_count, named, firsts) = firsts;
    // Separate birds from non-bird wildlife (and non-animal sound classes) when
    // multi-taxon labels are active so a birder's bird life list is never
    // silently inflated by frogs, insects, mammals, or anthropogenic sounds,
    // while researchers see the complete biodiversity inventory.
    let mut non_bird_by_class: BTreeMap<&str, usize> = BTreeMap::new();
    let mut non_bird_total = 0usize;
    let mut non_animal_total = 0usize;
    for f in &firsts {
        if let Some(cls) = non_bird_class(state, &f.sci) {
            *non_bird_by_class.entry(cls).or_default() += 1;
            non_bird_total += 1;
        } else if state
            .taxon(&f.sci)
            .and_then(|t| t.class.as_deref())
            .is_some_and(|c| {
                birdnet_core::detection::sound_class::is_non_animal_taxon_group(Some(c))
            })
        {
            non_animal_total += 1;
        }
    }
    let split_line = if non_bird_total > 0 || non_animal_total > 0 {
        let non_avian = i64::try_from(non_bird_total + non_animal_total).unwrap_or(i64::MAX);
        let bird_total = species_total.saturating_sub(non_avian);
        let bird_word = if bird_total == 1 { "bird" } else { "birds" };
        let mut segments = vec![format!("<b>{bird_total}</b> {bird_word}")];
        if non_bird_total > 0 {
            let mut breakdown: Vec<(&str, usize)> = non_bird_by_class.into_iter().collect();
            breakdown.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            let groups: Vec<String> = breakdown
                .into_iter()
                .map(|(cls, n)| {
                    let (plural, singular, _) = class_display(cls);
                    let label = if n == 1 {
                        singular.to_ascii_lowercase()
                    } else {
                        plural.to_ascii_lowercase()
                    };
                    format!("{n} {}", escape_html(&label))
                })
                .collect();
            segments.push(format!(
                "<b>{non_bird_total}</b> other wildlife ({})",
                groups.join(", "),
            ));
            segments.push(r#"<a href="/species?view=wildlife">Explore wildlife →</a>"#.to_string());
        }
        if non_animal_total > 0 {
            let label = if non_animal_total == 1 {
                "other sound"
            } else {
                "other sounds"
            };
            segments.push(format!("<b>{non_animal_total}</b> {label}"));
        }
        format!(
            r#"<p class="bnb-meta sp-life-split">{}</p>"#,
            segments.join(" · "),
        )
    } else {
        String::new()
    };
    let timeline =
        super::life_timeline::timeline_card(&super::today_date_string(), &firsts, state.names());

    let curve = super::viz::accumulation_curve(&points);
    let mut firsts_html = String::new();
    for (com, sci, date) in &named {
        let enc = simple_url_encode(com);
        let shown = state.names().name(sci, com);
        let tag = non_bird_class(state, sci).map_or_else(String::new, |cls| {
            let (_, singular, _) = class_display(cls);
            format!(
                r#"<span class="sp-taxon-tag">{}</span>"#,
                escape_html(singular)
            )
        });
        let _ = write!(
            firsts_html,
            r#"<a class="sp-first-row" href="/species/detail?name={enc}">{av}<div class="sp-cell-tx"><div class="sp-nm-line"><span class="sp-nm">{name}</span>{tag}</div><div class="sp-sci">{sci}</div></div><span class="when">{date}</span></a>"#,
            av = avatar(com, shown, sci, ""),
            name = escape_html(shown),
            sci = escape_html(sci),
            date = escape_html(date),
        );
    }

    format!(
        r#"<div class="sp-life-head">
  <div>
    <div class="sp-life-stat">
      <div><div class="v moss">{species_total}</div><div class="l">species all-time</div></div>
      <div><div class="v">{active_days}</div><div class="l">active days</div></div>
      <div><div class="v">{new_count}</div><div class="l">new this year</div></div>
    </div>
    {split_line}
    <p class="bnb-meta sp-life-lede">Every species your station has ever heard — {det} detections in all. The curve climbs fast at first, then each new visitor gets rarer, and more exciting.</p>
  </div>
  <div class="bnb-card pad"><div class="bnb-eyebrow">Your growing list</div><div class="sd-viz">{curve}</div></div>
</div>
{timeline}
<div class="bnb-card pad"><div class="section-header"><div><div class="bnb-eyebrow">Most recent</div><h2 class="sh-h">New to the list</h2></div></div><div class="sp-firsts">{firsts_html}</div></div>"#,
        det = super::group_thousands(det_total),
    )
}

/// The **Wildlife** view (`/species?view=wildlife` and `/wildlife`): dedicated
/// biodiversity gallery for every non-bird animal the classifier has heard
/// (amphibians, insects, mammals, reptiles — strictly data-driven from actual
/// detections, never pre-populating undetected categories).
fn wildlife_view(state: &AppState) -> String {
    let loaded = state.with_read_db(|conn| {
        let wl_species = birdnet_db::sqlite::wildlife_species_summary(conn, None, 10_000)?;
        let wl_sparks = birdnet_db::sqlite::wildlife_sparklines(conn, 14).unwrap_or_default();
        // Also merge any un-migrated non-avian rows still in `detections`
        // (e.g. stations/fixtures that have not run startup taxonomy backfill).
        let legacy_species = birdnet_db::sqlite::top_species(conn, 10_000)?;
        let legacy_sparks = birdnet_db::sqlite::species_sparklines(conn, 14).unwrap_or_default();
        let floor = super::confidence::station_floor_for(
            conn,
            state.classifier_setup().model_defaults().is_v301,
        );
        Ok::<_, birdnet_db::sqlite::DbError>((
            wl_species,
            wl_sparks,
            legacy_species,
            legacy_sparks,
            floor,
        ))
    });
    let (wl_species, wl_sparks, legacy_species, legacy_sparks, floor) = match loaded {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "wildlife view: query failed");
            return super::error_states::could_not_load("your wildlife detections");
        }
    };

    let mut sparks = legacy_sparks;
    for (k, v) in wl_sparks {
        sparks.insert(k, v);
    }

    let mut seen_sci: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut owned_species: Vec<(String, birdnet_db::sqlite::SpeciesCount)> = Vec::new();
    for s in wl_species {
        seen_sci.insert(s.sci_name.to_lowercase());
        owned_species.push((
            s.taxon_group,
            birdnet_db::sqlite::SpeciesCount {
                com_name: s.com_name,
                sci_name: s.sci_name,
                count: s.count,
                avg_confidence: s.avg_confidence,
            },
        ));
    }
    for s in legacy_species {
        if !seen_sci.contains(&s.sci_name.to_lowercase())
            && let Some(cls) = non_bird_class(state, &s.sci_name)
        {
            owned_species.push((cls.to_owned(), s));
        }
    }

    let mut by_class: BTreeMap<&str, Vec<&birdnet_db::sqlite::SpeciesCount>> = BTreeMap::new();
    let mut total_species = 0usize;
    let mut total_detections = 0_i64;
    for (cls, s) in &owned_species {
        by_class.entry(cls.as_str()).or_default().push(s);
        total_species += 1;
        total_detections += s.count;
    }

    if total_species == 0 {
        return r#"<div class="bnb-card pad sp-wl-empty">
  <div class="bnb-eyebrow">Beyond birds</div>
  <h2 class="sh-h">No non-bird wildlife heard yet</h2>
  <p class="bnb-meta">When BirdNET+ V3.0.1 is running without non-bird classes excluded, frogs, treefrogs, cicadas, crickets, bats, squirrels, and other vocal animals appear here — grouped by class with photographs, scientific names, and iNaturalist and GBIF references.</p>
  <p class="bnb-meta"><a href="/station/capture#species">Check species filter settings</a> · <a href="/species?view=list">Back to all species</a></p>
</div>"#.to_string();
    }

    let slots = super::viz::kit::station_slots_or_neutral(state, "wildlife view");
    let mut groups: Vec<(&str, Vec<&birdnet_db::sqlite::SpeciesCount>)> =
        by_class.into_iter().collect();
    groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(b.0)));

    // Biodiversity summary strip: totals plus one counter per actually detected
    // non-bird class.
    let det_label = if total_detections == 1 {
        "detection"
    } else {
        "detections"
    };
    let mut stat_tiles = format!(
        r#"<div><div class="v moss">{total_species}</div><div class="l">wildlife species</div></div>
<div><div class="v">{dets}</div><div class="l">{det_label}</div></div>"#,
        dets = super::group_thousands(total_detections),
    );
    for (cls, members) in &groups {
        let (plural, singular, _) = class_display(cls);
        let label = if members.len() == 1 {
            singular.to_ascii_lowercase()
        } else {
            plural.to_ascii_lowercase()
        };
        let _ = write!(
            stat_tiles,
            r#"<div><div class="v">{n}</div><div class="l">{label}</div></div>"#,
            n = members.len(),
            label = escape_html(&label),
        );
    }

    let mut sections = String::new();
    for (cls, members) in &groups {
        let (plural, _, blurb) = class_display(cls);
        let group_dets: i64 = members.iter().map(|s| s.count).sum();
        let mut cards = String::new();
        for s in members {
            let color = slots.colour(&s.com_name);
            let fallback_color = species_color(&s.com_name);
            let code = species_code(&s.com_name);
            let enc = simple_url_encode(&s.com_name);
            let enc_sci = simple_url_encode(&s.sci_name);
            let shown = state.names().name(&s.sci_name, &s.com_name);
            let spark = sparks
                .get(&s.com_name)
                .map_or_default(|d| sparkline(d, 72.0, 20.0, Some(&color)));
            let pill = conf_pill(s.avg_confidence * 100.0, floor);
            let _ = write!(
                cards,
                r#"<a class="sp-photo-card" href="/species/detail?name={enc}"><div class="bnb-card"><div class="bnb-photo sp-photo"><div class="ga-thumb-bg" data-style="background:color-mix(in oklab, {fallback_color} 15%, var(--surface))"><span class="display ga-code" data-style="--sp:{fallback_color}">{code}</span></div><img src="/api/v2/species/image/{enc_sci}/file" alt="{name}" loading="lazy" class="ga-img" data-hide-on-error></div><div class="sp-photo-meta"><div class="nm">{name}</div><div class="sp-sci">{sci}</div><div class="sp-wl-card-foot"><span class="sub">{count} heard</span>{pill}{spark}</div></div></div></a>"#,
                name = escape_html(shown),
                sci = escape_html(&s.sci_name),
                count = super::group_thousands(s.count),
            );
        }
        let group_det_word = if group_dets == 1 {
            "detection"
        } else {
            "detections"
        };
        let _ = write!(
            sections,
            r#"<section class="sp-wl-section"><div class="sp-wl-head"><div><h2 class="sh-h">{plural} <span class="sp-sci">{raw}</span></h2><p class="bnb-meta">{blurb}</p></div><div class="bnb-meta mono">{n} species · {dets} {group_det_word}</div></div><div class="sp-grid">{cards}</div></section>"#,
            plural = escape_html(plural),
            raw = escape_html(cls),
            n = members.len(),
            dets = super::group_thousands(group_dets),
        );
    }

    format!(r#"<div class="sp-life-stat sp-wl-stats">{stat_tiles}</div>{sections}"#)
}

/// Whether a species' 14-day sparkline shows any activity in the last 7 days.
fn active_this_week(spark: Option<&Vec<i64>>) -> bool {
    spark.is_some_and(|d| d.iter().rev().take(7).sum::<i64>() > 0)
}

/// Build the cumulative-species accumulation points (`(label, cum)`): every month from the
/// first species through this month, whether or not it added one, so the x axis is time and the
/// curve ends at the present (the life-list partial draws the same curve; this is one function).
fn accumulation_points(
    first_seen: &std::collections::HashMap<String, String>,
) -> Vec<(String, i64)> {
    let mut monthly: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for date in first_seen.values() {
        if let Some(month) = date.get(..7) {
            *monthly.entry(month.to_string()).or_default() += 1;
        }
    }
    let this_month = super::today_date_string()
        .get(..7)
        .unwrap_or_default()
        .to_string();
    super::life_list::accumulation_points(&monthly, &this_month)
}

/// Count of species whose first-ever detection falls in the current year.
fn new_this_year(first_seen: &std::collections::HashMap<String, String>) -> usize {
    let year_prefix = super::today_date_string()
        .get(..4)
        .unwrap_or("")
        .to_string();
    if year_prefix.is_empty() {
        return 0;
    }
    first_seen
        .values()
        .filter(|d| d.starts_with(&year_prefix))
        .count()
}

/// The `sp-count` headline for the list view.
fn species_count_line(n: usize, filter: &str, total: i64) -> String {
    let scope = if filter == "week" {
        " · active this week"
    } else {
        ""
    };
    format!(
        r#"<div class="sp-count"><b>{n}</b> species{scope} · {total} detections all-time</div>"#,
        total = super::group_thousands(total),
    )
}

/// An honest empty state for a species list with nothing in it.
///
/// With nothing narrowing it (no search, no "this week", no taxon) the station
/// has heard nothing, and says so, where to look and what to expect: the empty
/// state the dashboard uses for the same moment. Otherwise a search or a filter
/// matched nothing, and the words are about that.
fn empty_note(search: Option<&str>, narrowed: bool) -> String {
    if !narrowed {
        return super::empty_states::no_species();
    }
    let what = search.map_or_else(
        || "No species match this filter yet.".to_string(),
        |q| format!("No species match “{}”.", escape_html(q)),
    );
    format!(r#"<div class="bnb-card pad bnb-meta">{what}</div>"#)
}

async fn species_detail_page(
    State(state): State<AppState>,
    Query(query): Query<SpeciesQuery>,
    headers: HeaderMap,
) -> Html<String> {
    let Some(name) = query.name else {
        return super::render_page_for_request(
            "Species",
            "<p>No species specified.</p>",
            "species",
            &headers,
        );
    };

    let com_name = name.clone();
    let names = state.names_handle();
    let signed_in = crate::session::looks_signed_in(&headers);
    // Raw `detections` on purpose. This resolves a display name, not a number: a species whose
    // every detection has been rejected is gone from the species list and every aggregate, but a
    // link to its page may still exist. Reading the analytic view here would render that page
    // nameless rather than empty-but-explained. No row at all is a bird this station has no
    // record of, which gets one panel instead of seven empty cards (UIR-26); a read that failed
    // is neither, and says so, because a fault drawn as "not heard here yet" would be a claim
    // about the station's data that nothing had checked.
    let looked_up = state
        .run_blocking(move |state| {
            let sci = state.with_read_db(|conn| {
                rusqlite::OptionalExtension::optional(conn.query_row(
                    "SELECT Sci_Name FROM detections WHERE Com_Name = ?1 LIMIT 1",
                    [&com_name],
                    |row| row.get::<_, String>(0),
                ))
            })?;
            let panel = if sci.is_none() {
                let shown = state.names_handle().name("", &com_name).to_owned();
                Some(super::occurrence_page::unheard_panel(
                    state, &com_name, signed_in, &shown,
                ))
            } else {
                None
            };
            Ok::<_, rusqlite::Error>((sci, panel))
        })
        .await;
    let (sci_name, unheard) = match looked_up {
        Ok((sci, panel)) => (sci.unwrap_or_default(), panel),
        Err(e) => {
            tracing::warn!(error = %e, "species page: the species could not be looked up");
            return super::render_page_for_request(
                "Species",
                &super::error_states::could_not_load("this species"),
                "species",
                &headers,
            );
        }
    };

    // The URL, the htmx fragments' `?name=` and the search link carry the name
    // as stored; the heading and the tab title are in the station's language.
    let shown = names.name(&sci_name, &name).to_owned();
    let encoded = simple_url_encode(&name);
    let template = unheard.as_ref().map_or_else(
        || SPECIES_DETAIL_HTML.replace("{{unheard_panel}}", ""),
        |panel| without_marked(&SPECIES_DETAIL_HTML, "heard").replace("{{unheard_panel}}", panel),
    );
    let content = template
        .replace("{{species_name}}", &escape_html(&shown))
        .replace("{{scientific_name}}", &escape_html(&sci_name))
        .replace("{{species_encoded}}", &encoded)
        // Skeleton placeholders (O-16) shown until the htmx swap targets load.
        .replace("{{skel_species_status}}", &super::skeletons::pill_row(3))
        .replace("{{skel_hero}}", super::skeletons::hero_card())
        .replace("{{skel_species_stats}}", &super::skeletons::stat_row(4))
        .replace("{{skel_circadian}}", &super::skeletons::hourly_bars(24))
        .replace("{{skel_trend}}", super::skeletons::trend_line())
        .replace("{{skel_detections}}", &super::skeletons::list_rows(5));
    super::render_page_for_request(&shown, &content, "species", &headers)
}

/// `html` without every span from `<!--{marker}-->` to `<!--/{marker}-->`, the markers included.
fn without_marked(html: &str, marker: &str) -> String {
    let (open, close) = (format!("<!--{marker}-->"), format!("<!--/{marker}-->"));
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find(&open) {
        out.push_str(&rest[..start]);
        match rest[start..].find(&close) {
            Some(end) => rest = &rest[start + end + close.len()..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

async fn species_summary_partial(
    State(state): State<AppState>,
    Query(query): Query<SpeciesQuery>,
) -> impl axum::response::IntoResponse {
    let Some(name) = query.name else {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            "<p>No species specified.</p>".to_string(),
        );
    };
    let result = tokio::task::spawn_blocking(move || {
        state.with_read_db(|conn| birdnet_db::sqlite::species_summary(conn, &name))
    })
    .await;

    match result {
        Ok(Ok(Some(summary))) => {
            let conf_pct = summary.avg_confidence * 100.0;
            let html = format!(
                r#"<div class="stat-card"><div class="value">{c}</div><div class="label">Detections</div></div>
<div class="stat-card"><div class="value">{conf_pct:.0}%</div><div class="label">Avg Confidence</div></div>
<div class="stat-card"><div class="value">{f}</div><div class="label">First Seen</div></div>
<div class="stat-card"><div class="value">{l}</div><div class="label">Last Seen</div></div>"#,
                c = super::group_thousands(summary.count),
                f = escape_html(&summary.first_seen),
                l = escape_html(&summary.last_seen),
            );
            (StatusCode::OK, [(header::CONTENT_TYPE, "text/html")], html)
        }
        // A species this station has not heard — reached from search, a
        // shared link or a migration forecast — is not "not found": it is a
        // real bird with no records here. The same four tiles, honestly
        // empty, so the row keeps its shape. A bare `<p>` used to land in the
        // four-column grid and collapse it to a hairline box across the page.
        Ok(Ok(None)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            r#"<div class="stat-card"><div class="value">0</div><div class="label">Detections</div></div>
<div class="stat-card"><div class="value">—</div><div class="label">Avg Confidence</div></div>
<div class="stat-card"><div class="value">—</div><div class="label">First Seen</div></div>
<div class="stat-card"><div class="value">—</div><div class="label">Last Seen</div></div>"#
                .to_string(),
        ),
        // See `error_states::failed_partial` for why this is a 200.
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "species summary: query failed");
            super::error_states::failed_partial("this species' summary")
        }
        Err(e) => {
            tracing::warn!(error = %e, "species summary: task failed");
            super::error_states::failed_partial("this species' summary")
        }
    }
}

async fn species_hourly_partial(
    State(state): State<AppState>,
    Query(query): Query<SpeciesQuery>,
) -> impl axum::response::IntoResponse {
    let Some(name) = query.name else {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            "<p>No species specified.</p>".to_string(),
        );
    };
    let result = tokio::task::spawn_blocking(move || {
        state.with_read_db(|conn| birdnet_db::sqlite::species_hourly_activity(conn, &name))
    })
    .await;
    match result {
        // The chart's own empty state says "today", which is the dashboard's
        // window; this one is every date the station has.
        Ok(Ok(hours)) if hours.iter().all(|h| h.count == 0) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            r#"<p class="cht-empty">Not heard at this station yet.</p>"#.to_string(),
        ),
        Ok(Ok(hours)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            render_hourly_chart("species-hourly", &hours),
        ),
        // See `error_states::failed_partial` for why this is a 200.
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "species hourly chart: query failed");
            super::error_states::failed_partial("this species' hourly chart")
        }
        Err(e) => {
            tracing::warn!(error = %e, "species hourly chart: task failed");
            super::error_states::failed_partial("this species' hourly chart")
        }
    }
}

async fn species_daily_partial(
    State(state): State<AppState>,
    Query(query): Query<SpeciesQuery>,
) -> impl axum::response::IntoResponse {
    let Some(name) = query.name else {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            "<p>No species specified.</p>".to_string(),
        );
    };
    let result = tokio::task::spawn_blocking(move || {
        state.with_read_db(|conn| {
            let days = birdnet_db::sqlite::species_daily_counts(conn, &name, 14)?;
            // When the station was listening, so a day it was off is not drawn as a day this
            // bird was quiet. Unreadable means unknown, which draws nothing.
            let effort = match (days.first(), days.last()) {
                (Some(a), Some(b)) => super::listening::effort_by_date(conn, &a.date, &b.date).ok(),
                _ => None,
            };
            Ok::<_, birdnet_db::sqlite::DbError>((days, effort))
        })
    })
    .await;
    match result {
        // Fourteen calendar days, zeros included: fourteen empty bars say
        // nothing a sentence does not say better.
        Ok(Ok((days, _))) if days.iter().all(|d| d.count == 0) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            r#"<p class="cht-empty">Not heard in the last 14 days.</p>"#.to_string(),
        ),
        Ok(Ok((days, effort))) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            render_daily_chart_pair("species-daily", &days, None, effort.as_ref()),
        ),
        // See `error_states::failed_partial` for why this is a 200.
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "species daily chart: query failed");
            super::error_states::failed_partial("this species' daily chart")
        }
        Err(e) => {
            tracing::warn!(error = %e, "species daily chart: task failed");
            super::error_states::failed_partial("this species' daily chart")
        }
    }
}

/// The year as a calendar for one species: a cell a day for the last 365 days, coloured by
/// how many times it was heard, with the days the station was not listening hatched so they
/// are not read as days the bird was quiet.
async fn species_year_partial(
    State(state): State<AppState>,
    Query(query): Query<SpeciesQuery>,
) -> impl axum::response::IntoResponse {
    let Some(name) = query.name else {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            "<p>No species specified.</p>".to_string(),
        );
    };
    let result = tokio::task::spawn_blocking(move || {
        state.with_read_db(|conn| {
            let days = birdnet_db::sqlite::species_daily_counts(conn, &name, 365)?;
            let effort = match (days.first(), days.last()) {
                (Some(a), Some(b)) => super::listening::effort_by_date(conn, &a.date, &b.date).ok(),
                _ => None,
            };
            Ok::<_, birdnet_db::sqlite::DbError>((days, effort))
        })
    })
    .await;
    let html = match result {
        Ok(Ok((days, _))) if days.iter().all(|d| d.count == 0) => {
            r#"<p class="cht-empty">Not heard in the last year.</p>"#.to_string()
        }
        Ok(Ok((days, effort))) => {
            let counts: std::collections::BTreeMap<String, i64> = days
                .iter()
                .filter(|d| d.count > 0)
                .map(|d| (d.date.clone(), d.count))
                .collect();
            let (from, to) = (
                days.first().map_or("", |d| d.date.as_str()),
                days.last().map_or("", |d| d.date.as_str()),
            );
            super::viz::heat::calendar(&super::viz::heat::Calendar {
                id: "species-year",
                from,
                to,
                counts: &counts,
                effort: effort.as_ref(),
                unit: "detections",
                name: "This species through the year",
            })
        }
        // See `error_states::failed_partial` for why this is a 200.
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "species year calendar: query failed");
            return super::error_states::failed_partial("this species' year");
        }
        Err(e) => {
            tracing::warn!(error = %e, "species year calendar: task failed");
            return super::error_states::failed_partial("this species' year");
        }
    };
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/html")], html)
}

async fn species_detections_partial(
    State(state): State<AppState>,
    Query(query): Query<SpeciesQuery>,
) -> impl axum::response::IntoResponse {
    let Some(name) = query.name else {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            "<p>No species specified.</p>".to_string(),
        );
    };
    let result = tokio::task::spawn_blocking(move || {
        state.with_read_db(|conn| {
            let floor = super::confidence::station_floor_for(
                conn,
                state.classifier_setup().model_defaults().is_v301,
            );
            birdnet_db::sqlite::detections_by_species(conn, &name, 20).map(|d| (d, floor))
        })
    })
    .await;

    match result {
        Ok(Ok((detections, floor))) => {
            if detections.is_empty() {
                return (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/html")],
                    r#"<p class="spp-muted">No detections found.</p>"#.to_string(),
                );
            }
            let mut html = String::from(
                r"<table><thead><tr><th>Confidence</th><th>Time</th><th>Date</th></tr></thead><tbody>",
            );
            for d in &detections {
                let _ = write!(
                    html,
                    r"<tr><td>{conf}</td><td>{t}</td><td>{dt}</td></tr>",
                    conf = conf_pill(d.confidence * 100.0, floor),
                    t = crate::display::clock(&d.time),
                    dt = escape_html(&d.date),
                );
            }
            html.push_str("</tbody></table>");
            (StatusCode::OK, [(header::CONTENT_TYPE, "text/html")], html)
        }
        // See `error_states::failed_partial` for why this is a 200.
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "species detections: query failed");
            super::error_states::failed_partial("this species' detections")
        }
        Err(e) => {
            tracing::warn!(error = %e, "species detections: task failed");
            super::error_states::failed_partial("this species' detections")
        }
    }
}

async fn species_info_partial(
    State(state): State<AppState>,
    Query(query): Query<SpeciesQuery>,
) -> impl axum::response::IntoResponse {
    let Some(name) = query.name else {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            "<p>No species specified.</p>".to_string(),
        );
    };

    let com_name = name.clone();
    let state_clone = state.clone();
    let sci_name = tokio::task::spawn_blocking(move || {
        state_clone.with_read_db(|conn| {
            conn.query_row(
                "SELECT Sci_Name FROM detections WHERE Com_Name = ?1 LIMIT 1",
                [&com_name],
                |row| row.get::<_, String>(0),
            )
            .unwrap_or_default()
        })
    })
    .await
    .unwrap_or_default();

    let mut html = String::new();
    // What is drawn; `name` stays the key for the cache and the external links.
    let shown = state.names().name(&sci_name, &name).to_owned();

    // Species photos are cached by *scientific* name so the gallery,
    // species-detail, and detection-detail pages share one entry per bird
    // (falling back to the common name only if the scientific lookup failed).
    let img_key = if sci_name.is_empty() {
        name.clone()
    } else {
        sci_name.clone()
    };

    // The /file image route is cache-only, so warm this species' photo in the
    // background (non-blocking) on first view — a later view then shows it. A picture cached
    // before credits were kept is replaced the same way, by one that comes with its credit.
    if let Some(cache) = state.image_cache()
        && !img_key.is_empty()
        && cache
            .get_cached(&img_key)
            .is_none_or(|img| img.credit.is_none())
    {
        let key_bg = img_key.clone();
        tokio::spawn(async move {
            let _ = cache.get_image(&key_bg).await;
        });
    }

    if let Some(cache) = state.image_cache()
        && let Some(image) = cache.get_cached(&img_key)
    {
        if image.cached_path.is_some() {
            let enc = simple_url_encode(&img_key);
            let _ = write!(
                html,
                r#"<img src="/api/v2/species/image/{enc}/file" alt="{alt}" class="spp-info-img" />"#,
                alt = escape_html(&shown),
            );
        }
        // The picture's credit: who made it, where it is from and on what terms. A picture is
        // not shown without one, so this is not optional decoration.
        if image.cached_path.is_some()
            && let Some(credit) = &image.credit
        {
            let _ = write!(
                html,
                r#"<p class="bnb-meta spp-credit">Photo: {} · <a href="/system/credits">All picture credits</a></p>"#,
                super::credits::credit_html(credit),
            );
        }
        // The description is the article's opening, which is Wikipedia's text: CC BY-SA, so it
        // is said where it is from and linked to its source.
        if let Some(desc) = &image.description {
            let _ = write!(html, r#"<p class="spp-desc">{}</p>"#, escape_html(desc));
            if let Some(url) = image
                .wiki_url
                .as_deref()
                .and_then(super::credits::safe_href)
            {
                let _ = write!(
                    html,
                    r#"<p class="bnb-meta spp-source">Text from <a href="{}" target="_blank" rel="noopener">Wikipedia</a> (CC BY-SA 4.0).</p>"#,
                    escape_html(url),
                );
            }
        }
    }

    if html.is_empty() {
        // Two different reasons, and they used to share one sentence that told a
        // station with the cache already on to "enable" it. The reader is a
        // person with a garden, so the first thing said is what is going on; the
        // flag, for whoever installed the station, comes second and only when it
        // is the thing that is missing.
        let why = if state.image_cache().is_some() {
            "A photo and a short description appear here once the station has fetched \
             them from Wikipedia or iNaturalist, which needs an internet connection."
        } else {
            "Photos and descriptions are switched off on this station. For whoever set it \
             up: start it with <code>--image-cache-dir</code> to turn them on."
        };
        html = format!(
            r#"<p class="spp-muted">No additional info for <em>{}</em> yet.</p>
<p class="spp-muted-sm">{why}</p>"#,
            escape_html(&shown),
        );
    }

    // The taxonomy line, and the way back to "everything else like this"
    // (`G-15`). Only what the label file states, and only when it states it.
    html.push_str(&taxonomy_line(&state, &sci_name));

    // External reference links: bird species link to eBird / All About Birds
    // (plus canonical iNaturalist when `inat_id` is known); non-bird wildlife
    // links directly to iNaturalist and GBIF rather than showing a false
    // missing-eBird-code warning or a 404 All About Birds page.
    let info_site = state.info_site();
    if info_site != "none" {
        html.push_str(&external_links(&state, info_site, &sci_name, &name, &shown));
    }

    (StatusCode::OK, [(header::CONTENT_TYPE, "text/html")], html)
}

/// External reference links for a species detail card.
///
/// For non-bird wildlife (`Amphibia`, `Insecta`, `Mammalia`, `Reptilia`, …),
/// eBird and All About Birds have no pages; link directly to iNaturalist (using
/// BirdNET+ V3.0.1's canonical `inat_id` when present) and GBIF instead.
fn external_links(
    state: &AppState,
    info_site: &str,
    sci_name: &str,
    com_name: &str,
    shown: &str,
) -> String {
    let taxon = state.taxon(sci_name);
    if taxon
        .and_then(|t| t.class.as_deref())
        .is_some_and(|c| birdnet_core::detection::sound_class::is_non_animal_taxon_group(Some(c)))
    {
        return String::new();
    }
    let inat_url = taxon
        .and_then(|t| t.inat_id.as_deref())
        .filter(|id| {
            id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<u64>().is_ok_and(|n| n > 0)
        })
        .map(|id| format!("https://www.inaturalist.org/taxa/{id}"));
    let lookup_name = if sci_name.is_empty() { shown } else { sci_name };

    if non_bird_class(state, sci_name).is_some() {
        let inat = inat_url.unwrap_or_else(|| {
            format!(
                "https://www.inaturalist.org/taxa/search?q={}",
                simple_url_encode(lookup_name)
            )
        });
        let gbif = format!(
            "https://www.gbif.org/species/search?q={}",
            simple_url_encode(lookup_name)
        );
        return format!(
            r#"<p class="spp-mt"><a href="{inat}" target="_blank" rel="noopener" class="spp-link">View on iNaturalist</a> · <a href="{gbif}" target="_blank" rel="noopener" class="spp-link">GBIF</a></p>"#,
        );
    }

    let mut out = match info_site {
        "allaboutbirds" => {
            let encoded_com = simple_url_encode(com_name);
            format!(
                r#"<p class="spp-mt"><a href="https://www.allaboutbirds.org/guide/{encoded_com}" target="_blank" rel="noopener" class="spp-link">View on All About Birds</a></p>"#,
            )
        }
        _ => ebird_link(state.ebird_species_code(sci_name), shown),
    };
    if let Some(inat) = inat_url {
        let _ = write!(
            out,
            r#"<p class="spp-mt"><a href="{inat}" target="_blank" rel="noopener" class="spp-link">View on iNaturalist</a></p>"#,
        );
    }
    out
}

/// The taxonomy line of the species panel: class · order · genus, each a link
/// back to the species list filtered to it (`G-15`).
///
/// Empty when the station has no classifier label file, or has one that says
/// nothing about this species. There is no family here because the label file
/// has no family column — see [`crate::state::Taxon`] — and inventing one from
/// the genus would put a guess beside two stated facts.
fn taxonomy_line(state: &AppState, scientific_name: &str) -> String {
    if scientific_name.is_empty() {
        return String::new();
    }
    let Some(taxon) = state.taxon(scientific_name) else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for rank in [Rank::Class, Rank::Order, Rank::Genus] {
        if let Some(value) = rank.of(taxon) {
            let label = if rank == Rank::Class {
                let (plural, _, _) = class_display(value);
                if plural.eq_ignore_ascii_case(value) {
                    escape_html(value)
                } else {
                    format!("{} ({})", escape_html(plural), escape_html(value))
                }
            } else {
                escape_html(value)
            };
            parts.push(format!(
                r#"<a href="/species?view=list&amp;filter=all&amp;rank={key}&amp;taxon={enc}" class="spp-link">{label}</a>"#,
                key = rank.key(),
                enc = simple_url_encode(value),
            ));
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    format!(r#"<p class="spp-mt bnb-meta">{}</p>"#, parts.join(" · "))
}

/// The "View on eBird" line of the species panel (NP-1).
///
/// eBird's species pages are keyed on the six-letter eBird species code
/// (`https://ebird.org/species/zothaw`), not on the scientific name: the link
/// this replaced put the name in the path and every one of them 404'd. The
/// code comes from the geomodel's label file, so a station without that file
/// has none — and then this says so, in words for the reader with the flag that
/// supplies it after, for whoever installed the station, rather than linking to a
/// page that is not there.
fn ebird_link(code: Option<&str>, shown_name: &str) -> String {
    code.map_or_else(
        || {
            format!(
                r#"<p class="spp-muted-sm">No eBird link for <em>{}</em>: this station was set up without the range model that carries eBird's species codes. For whoever set it up: <code>--metadata-labels</code> supplies them.</p>"#,
                escape_html(shown_name),
            )
        },
        |code| {
            format!(
                r#"<p class="spp-mt"><a href="https://ebird.org/species/{}" target="_blank" rel="noopener" class="spp-link">View on eBird</a></p>"#,
                simple_url_encode(code),
            )
        },
    )
}

/// HTMX partial: the pill row under the species headline on the detail page.
///
/// It carries only what the tiles under it do not: the range filter's "held back" link. It
/// repeated the tiles' count, first and last day and mean confidence (UIR-24).
async fn species_status_partial(
    State(state): State<AppState>,
    Query(query): Query<SpeciesQuery>,
) -> impl axum::response::IntoResponse {
    let Some(name) = query.name else {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            String::new(),
        );
    };
    // The summary and the range filter's verdict in one blocking call: the
    // second may run the range model, and neither belongs on the async runtime.
    let result = state
        .run_blocking(move |state| {
            let summary =
                state.with_read_db(|conn| birdnet_db::sqlite::species_summary(conn, &name));
            // Only for a species the station has heard, and only when the filter
            // would hold it back this week: the way from "why is this bird not
            // heard more" to the answer.
            let held_back = match &summary {
                Ok(Some(_)) => super::occurrence_page::held_back_pill(state, &name),
                _ => String::new(),
            };
            (summary, held_back)
        })
        .await;

    let html = match result {
        (Ok(Some(_)), held_back) => held_back,
        (Ok(None), _) => r#"<span class="bnb-pill">No detections yet</span>"#.to_string(),
        _ => String::new(),
    };
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/html")], html)
}

/// HTMX partial: "best detection" hero card — the highest-confidence clip for
/// the species, with the reference photo, spectrogram, and an audio scrubber.
async fn species_hero_partial(
    State(state): State<AppState>,
    Query(query): Query<SpeciesQuery>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let Some(name) = query.name else {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            String::new(),
        )
            .into_response();
    };

    let lookup_name = name.clone();
    let state_clone = state.clone();
    let read = tokio::task::spawn_blocking(move || {
        state_clone.with_read_db(|conn| -> Result<_, rusqlite::Error> {
            use rusqlite::OptionalExtension as _;
            // Shares `CLIP_AVAILABLE` with every other play-button surface, so
            // this page cannot end up offering audio the Recordings browser
            // knows has been reclaimed.
            let sql = format!(
                "SELECT Date, Time, Confidence, File_Name \
                 FROM detections_analytic \
                 WHERE Com_Name = ?1 AND {clip} \
                 ORDER BY Confidence DESC LIMIT 1",
                clip = birdnet_db::sqlite::CLIP_AVAILABLE,
            );
            // `optional()` is the discrimination: no row is "no clip yet", an
            // error is "could not look". Both used to be `.ok()` -> `None`, and
            // the page told the operator of a station whose database had failed
            // that no recording had been captured for a bird heard a hundred
            // times.
            let best = conn
                .query_row(&sql, [&lookup_name], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, f64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })
                .optional()?;
            // With nothing to play, whether there ever was anything: retention
            // reclaims clips and keeps the rows, and "no recording captured"
            // is false for a bird recorded a hundred times last spring.
            let reclaimed = if best.is_none() {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM detections_analytic \
                     WHERE Com_Name = ?1 AND Clip_Pruned_At IS NOT NULL)",
                    [&lookup_name],
                    |r| r.get::<_, bool>(0),
                )?
            } else {
                false
            };
            Ok((best, reclaimed))
        })
    })
    .await;

    let best = match read {
        Ok(Ok(best)) => best,
        // See `error_states::failed_partial` for why this is a 200.
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "species hero: query failed");
            return super::error_states::failed_partial("this species' best recording")
                .into_response();
        }
        Err(e) => {
            tracing::warn!(error = %e, "species hero: task failed");
            return super::error_states::failed_partial("this species' best recording")
                .into_response();
        }
    };

    let (Some((date, time, conf, file_name)), _) = best else {
        let (caption, note) = if best.1 {
            (
                "clips reclaimed",
                "Its recordings have been reclaimed to free space; its detections are all kept.",
            )
        } else {
            ("no clip yet", "No recording captured for this species yet.")
        };
        let html = format!(
            r#"<div class="bnb-eyebrow spp-mb8">Best detection</div>
<div class="bnb-photo spp-photo-empty" data-caption="{caption}"></div>
<p class="bnb-meta spp-mt8">{note}</p>"#
        );
        return (StatusCode::OK, [(header::CONTENT_TYPE, "text/html")], html).into_response();
    };

    let basename = std::path::Path::new(&file_name)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or(file_name);
    let safe_file = escape_html(&basename);
    let time_short = crate::display::clock(time.get(0..5).unwrap_or(&time));
    let conf_pct = conf * 100.0;

    // The hero is the *recording* — the spectrogram and audio of the loudest
    // call. The species reference photo lives in the "About this species" card
    // below, so it isn't shown (cropped, and a second time) on the same page.
    let html = format!(
        r#"<div class="bnb-eyebrow spp-mb8">Best detection</div>
<img src="/api/v2/spectrogram/{safe_file}" alt="Spectrogram of the loudest detected call" data-hide-on-error class="spp-spectrogram" />
<audio controls preload="metadata" class="spp-audio"><source src="/api/v2/recordings/{safe_file}" type="audio/wav"></audio>
<div class="bnb-meta mono spp-mt8">{conf_pct:.0}% confidence · {date} {time_short}</div>"#,
    );

    (StatusCode::OK, [(header::CONTENT_TYPE, "text/html")], html).into_response()
}

/// HTMX partial: companion species (co-occurrence).
async fn species_companions_partial(
    State(state): State<AppState>,
    Query(query): Query<SpeciesQuery>,
) -> impl axum::response::IntoResponse {
    let Some(name) = query.name else {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html")],
            "<p>No species specified.</p>".to_string(),
        );
    };

    let names = state.names_handle();
    let result = tokio::task::spawn_blocking(move || {
        state.with_read_db(|conn| birdnet_db::sqlite::companion_species(conn, &name, 30, 10))
    })
    .await;

    match result {
        Ok(Ok(companions)) => {
            if companions.is_empty() {
                return (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/html")],
                    r#"<p class="spp-muted">No companion species data yet.</p>"#.to_string(),
                );
            }
            // Ranked by the share of their days in common, not by how many (UIC-04).
            let trigger = names.name_of_stored(&companions[0].trigger);
            let mut html = String::from(
                r"<table data-fits-phone><thead><tr><th>Companion</th><th>Heard on the same day</th><th>Share of their days</th></tr></thead><tbody>",
            );
            for c in &companions {
                let enc = simple_url_encode(&c.companion);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let share = (c.overlap.clamp(0.0, 1.0) * 100.0).round() as u32;
                let _ = write!(
                    html,
                    r#"<tr><td><a href="/species/detail?name={enc}" class="spp-inherit">{name}</a></td><td>{days}</td><td>{share}%</td></tr>"#,
                    name = escape_html(names.name_of_stored(&c.companion)),
                    days = super::correlation::companion_days_text(c, trigger),
                );
            }
            html.push_str("</tbody></table>");
            (StatusCode::OK, [(header::CONTENT_TYPE, "text/html")], html)
        }
        // See `error_states::failed_partial` for why this is a 200.
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "species companions: query failed");
            super::error_states::failed_partial("the species heard alongside this one")
        }
        Err(e) => {
            tracing::warn!(error = %e, "species companions: task failed");
            super::error_states::failed_partial("the species heard alongside this one")
        }
    }
}

// ── browsing by taxonomic rank (G-15) ───────────────────────────────────
//
// The gates below were written against the pre-feature page and observed
// failing: `HomeParams` had no `rank`/`taxon`, `AppState` no taxonomy, and the
// two grid views no way to narrow to a rank, so each of these asserts
// something that did not exist. Where a gate could be satisfied by a filter
// that simply drops everything, or by a chip row that always renders, the
// counterpart is here too.
#[cfg(test)]
mod taxonomy_browsing_tests {
    use super::*;
    use crate::state::Taxon;
    use birdnet_db::sqlite::SpeciesCount;

    fn taxon(class: &str, order: &str, genus: &str) -> Taxon {
        Taxon {
            class: Some(class.to_owned()),
            order: Some(order.to_owned()),
            genus: Some(genus.to_owned()),
            inat_id: None,
            birdnet_id: None,
        }
    }

    /// Four species over three orders, so a filter that keeps everything and
    /// one that keeps nothing both fail.
    fn state_with_taxonomy() -> AppState {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        AppState::from_connection(conn, std::path::PathBuf::from(":memory:")).with_taxonomy([
            (
                "Dryobates villosus",
                taxon("Aves", "Piciformes", "Dryobates"),
            ),
            (
                "Dryobates pubescens",
                taxon("Aves", "Piciformes", "Dryobates"),
            ),
            ("Strix varia", taxon("Aves", "Strigiformes", "Strix")),
            (
                "Tettigonia viridissima",
                taxon("Insecta", "Orthoptera", "Tettigonia"),
            ),
        ])
    }

    fn species() -> Vec<SpeciesCount> {
        [
            ("Hairy Woodpecker", "Dryobates villosus"),
            ("Downy Woodpecker", "Dryobates pubescens"),
            ("Barred Owl", "Strix varia"),
            ("Great Green Bush-Cricket", "Tettigonia viridissima"),
        ]
        .into_iter()
        .map(|(com, sci)| SpeciesCount {
            com_name: com.to_owned(),
            sci_name: sci.to_owned(),
            count: 1,
            avg_confidence: 0.9,
        })
        .collect()
    }

    fn params(rank: Option<&str>, taxon: Option<&str>) -> HomeParams {
        HomeParams {
            view: None,
            filter: None,
            q: None,
            rank: rank.map(str::to_owned),
            taxon: taxon.map(str::to_owned),
        }
    }

    #[test]
    fn a_rank_and_a_value_select_exactly_the_species_at_that_rank() {
        let state = state_with_taxonomy();
        for (rank, value, expected) in [
            (
                "order",
                "Piciformes",
                vec!["Dryobates villosus", "Dryobates pubescens"],
            ),
            ("order", "Strigiformes", vec!["Strix varia"]),
            (
                "genus",
                "Dryobates",
                vec!["Dryobates villosus", "Dryobates pubescens"],
            ),
            ("class", "Insecta", vec!["Tettigonia viridissima"]),
            (
                "class",
                "Aves",
                vec!["Dryobates villosus", "Dryobates pubescens", "Strix varia"],
            ),
        ] {
            let filter = TaxonFilter::from_params(&params(Some(rank), Some(value)))
                .unwrap_or_else(|| panic!("{rank}={value} must parse"));
            let kept: Vec<&str> = species()
                .iter()
                .filter(|s| filter.admits(&state, &s.sci_name))
                .map(|s| s.sci_name.clone())
                .map(|s| Box::leak(s.into_boxed_str()) as &str)
                .collect();
            assert_eq!(kept, expected, "for {rank}={value}");
        }
    }

    /// The value is matched case-insensitively — a chip's own link is exact,
    /// but a bookmarked or hand-typed URL is not.
    #[test]
    fn the_value_is_matched_case_insensitively() {
        let state = state_with_taxonomy();
        let filter = TaxonFilter::from_params(&params(Some("order"), Some("piciFORMES"))).unwrap();
        assert!(filter.admits(&state, "Dryobates villosus"));
        assert!(!filter.admits(&state, "Strix varia"));
    }

    /// A rank the page does not know, a missing half of the pair, or a blank
    /// value is **no filter**, not an empty page. A station whose URL carries
    /// `rank=family` must still show its species.
    #[test]
    fn an_unusable_rank_or_value_is_no_filter_rather_than_an_empty_list() {
        for (rank, value) in [
            (Some("family"), Some("Picidae")),
            (Some("order"), None),
            (None, Some("Piciformes")),
            (Some("order"), Some("   ")),
            (None, None),
        ] {
            assert!(
                TaxonFilter::from_params(&params(rank, value)).is_none(),
                "rank={rank:?} taxon={value:?} must not become a filter"
            );
        }
    }

    /// A species the station has no taxonomy for does not match any rank. The
    /// counterpart to the selection gate: without this, a filter that returned
    /// `true` on a missing taxon would still pass the tests above for every
    /// species that *does* have one.
    #[test]
    fn a_species_with_no_taxonomy_matches_no_rank() {
        let state = state_with_taxonomy();
        let filter = TaxonFilter::from_params(&params(Some("order"), Some("Piciformes"))).unwrap();
        assert!(!filter.admits(&state, "Corvus corax"));
    }

    /// The chips are built from the species on the page, in count order, and
    /// the active one is marked.
    #[test]
    fn the_chip_row_offers_the_orders_this_station_actually_has() {
        let state = state_with_taxonomy();
        let html = order_chips(&state, &species(), "list", "all", None, None);

        assert!(html.contains("Piciformes"), "{html}");
        assert!(html.contains("Strigiformes"), "{html}");
        assert!(html.contains("Orthoptera"), "{html}");
        assert!(
            !html.contains("Passeriformes"),
            "only the orders on the page, not the classifier's 75: {html}"
        );
        // Two woodpeckers put Piciformes first; the other two tie and sort by
        // name, so Orthoptera precedes Strigiformes.
        let pos = |needle: &str| {
            html.find(needle)
                .unwrap_or_else(|| panic!("{needle} in {html}"))
        };
        assert!(pos("Piciformes") < pos("Orthoptera"), "{html}");
        assert!(pos("Orthoptera") < pos("Strigiformes"), "{html}");
        assert!(
            html.contains(r#"<a class="sp-chip active" href="/species?view=list&amp;filter=all">All orders</a>"#),
            "with no filter chosen, All orders is the active chip: {html}"
        );

        let active = TaxonFilter::from_params(&params(Some("order"), Some("Piciformes"))).unwrap();
        let chosen = order_chips(&state, &species(), "list", "all", None, Some(&active));
        assert!(
            chosen.contains(r#"&amp;rank=order&amp;taxon=Strigiformes">Strigiformes"#),
            "the other orders stay reachable once one is chosen: {chosen}"
        );
        assert!(
            !chosen.contains(r#"<a class="sp-chip active" href="/species?view=list&amp;filter=all">All orders</a>"#),
            "All orders is no longer the active chip: {chosen}"
        );
    }

    /// No taxonomy, or only one order, means no chip row: a control offering
    /// the only choice there is is furniture.
    #[test]
    fn there_is_no_chip_row_without_a_choice_to_make() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let bare = AppState::from_connection(conn, std::path::PathBuf::from(":memory:"));
        assert_eq!(
            order_chips(&bare, &species(), "list", "all", None, None),
            "",
            "no taxonomy means no orders, so no row"
        );

        let state = state_with_taxonomy();
        let one_order: Vec<SpeciesCount> = species()
            .into_iter()
            .filter(|s| s.sci_name.starts_with("Dryobates"))
            .collect();
        assert_eq!(
            order_chips(&state, &one_order, "list", "all", None, None),
            "",
            "both woodpeckers are Piciformes, so there is nothing to choose"
        );
    }

    /// A search term survives a chip click, and the chosen order survives a
    /// search — each used to be dropped by the other's link.
    #[test]
    fn a_search_and_a_chosen_order_each_survive_the_other() {
        let state = state_with_taxonomy();
        let html = order_chips(&state, &species(), "list", "all", Some("wood pecker"), None);
        assert!(
            html.contains("&amp;q=wood%20pecker&amp;rank=order"),
            "a chip link keeps the search: {html}"
        );

        let active = TaxonFilter::from_params(&params(Some("order"), Some("Piciformes"))).unwrap();
        let controls = controls("list", "all", Some("owl"), Some(&active));
        assert!(
            controls.contains(r#"<input type="hidden" name="rank" value="order">"#)
                && controls.contains(r#"<input type="hidden" name="taxon" value="Piciformes">"#),
            "the search form keeps the order: {controls}"
        );
        assert!(
            controls.contains("/species?view=photos&amp;rank=order&amp;taxon=Piciformes"),
            "so does the view switcher: {controls}"
        );
    }

    /// The detail panel's taxonomy line links each rank back to the list, and
    /// says nothing at all when the station has no taxonomy for the species.
    #[test]
    fn the_detail_panel_links_each_rank_back_to_the_list() {
        let state = state_with_taxonomy();
        let line = taxonomy_line(&state, "Dryobates villosus");
        for (rank, value) in [
            ("class", "Aves"),
            ("order", "Piciformes"),
            ("genus", "Dryobates"),
        ] {
            assert!(
                line.contains(&format!("rank={rank}&amp;taxon={value}")),
                "{rank} must link to the filtered list: {line}"
            );
        }
        assert!(
            !line.contains("family"),
            "the label file states no family, so the panel must not show one: {line}"
        );
        assert_eq!(taxonomy_line(&state, "Corvus corax"), "");
        assert_eq!(taxonomy_line(&state, ""), "");
    }

    /// Class chips separate birds from non-bird wildlife on V3.0.1 stations
    /// (even when no `order` column exists) and stay absent on bird-only
    /// stations.
    #[test]
    fn class_chips_group_birds_and_non_bird_wildlife_when_multiple_classes_exist() {
        let state = state_with_taxonomy();
        let html = class_chips(&state, &species(), "list", "all", None, None);
        assert!(html.contains("All wildlife"), "{html}");
        assert!(
            html.contains("Birds <span class=\"bnb-meta\">3</span>"),
            "{html}"
        );
        assert!(
            html.contains("Insects <span class=\"bnb-meta\">1</span>"),
            "{html}"
        );
        assert!(
            html.find("Birds").unwrap() < html.find("Insects").unwrap(),
            "Birds come first: {html}"
        );
        // Never invent undetected classes like Fish or Amphibians.
        assert!(
            !html.contains("Amphibians") && !html.contains("Fish"),
            "{html}"
        );

        // Single-class (birds only): no chip row at all.
        let birds_only: Vec<SpeciesCount> = species()
            .into_iter()
            .filter(|s| s.sci_name != "Tettigonia viridissima")
            .collect();
        assert_eq!(
            class_chips(&state, &birds_only, "list", "all", None, None),
            ""
        );
    }

    /// Non-bird wildlife receives canonical iNaturalist and GBIF links rather
    /// than a broken All About Birds link or a misleading missing-eBird-code
    /// warning.
    #[test]
    fn non_bird_wildlife_links_to_inaturalist_and_gbif_not_ebird() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let state = AppState::from_connection(conn, std::path::PathBuf::from(":memory:"))
            .with_taxonomy([(
                "Hyla versicolor",
                Taxon {
                    class: Some("Amphibia".to_owned()),
                    order: None,
                    genus: Some("Hyla".to_owned()),
                    inat_id: Some("23861".to_owned()),
                    birdnet_id: None,
                },
            )]);
        for site in ["ebird", "allaboutbirds"] {
            let html = external_links(
                &state,
                site,
                "Hyla versicolor",
                "Gray Treefrog",
                "Gray Treefrog",
            );
            assert!(
                html.contains("https://www.inaturalist.org/taxa/23861"),
                "{site}: must link canonical iNaturalist taxon id: {html}"
            );
            assert!(
                html.contains("https://www.gbif.org/species/search?q=Hyla%20versicolor"),
                "{site}: must include GBIF researcher link: {html}"
            );
            assert!(
                !html.contains("ebird.org")
                    && !html.contains("allaboutbirds.org")
                    && !html.contains("--metadata-labels"),
                "{site}: non-bird must not show bird-only link or warning: {html}"
            );
        }
    }

    /// Non-animal sound classes (`Anthropogenic`, `Geophony`, `Music`) are
    /// never classified as wildlife.
    #[test]
    fn non_animal_sound_groups_are_not_wildlife() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let state = AppState::from_connection(conn, std::path::PathBuf::from(":memory:"))
            .with_taxonomy([
                (
                    "Chainsaw",
                    Taxon {
                        class: Some("Anthropogenic".to_owned()),
                        order: None,
                        genus: None,
                        inat_id: None,
                        birdnet_id: None,
                    },
                ),
                (
                    "Hyla versicolor",
                    Taxon {
                        class: Some("Amphibia".to_owned()),
                        order: None,
                        genus: Some("Hyla".to_owned()),
                        inat_id: Some("23861".to_owned()),
                        birdnet_id: None,
                    },
                ),
            ]);
        assert_eq!(non_bird_class(&state, "Chainsaw"), None);
        assert_eq!(non_bird_class(&state, "Hyla versicolor"), Some("Amphibia"));
        // Non-animal sounds receive no bird/wildlife external reference link.
        assert_eq!(
            external_links(&state, "ebird", "Chainsaw", "Chainsaw", "Chainsaw"),
            ""
        );
        assert_eq!(
            external_links(&state, "allaboutbirds", "Chainsaw", "Chainsaw", "Chainsaw"),
            ""
        );
    }

    /// Wildlife view groups actually detected non-bird animals by class with
    /// photos, scientific names, counts, and confidence pills, omits birds and
    /// non-animal sound classes, never fabricates undetected groups like Fish,
    /// and renders an honest empty state on bird-only stations.
    #[test]
    fn wildlife_and_lifelist_views_separate_birds_wildlife_and_non_animal_sounds() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        birdnet_db::migration::migrate(&conn).unwrap();
        let insert = |com: &str, sci: &str, conf: f64| {
            conn.execute(
                "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, Lat, Lon, Cutoff, Week, Sens, Overlap, File_Name)
                 VALUES ('2026-10-08', '21:30:00', ?1, ?2, ?3, 52.0, 5.0, 0.7, 40, 1.0, 0.0, 'clip.wav')",
                rusqlite::params![sci, com, conf],
            )
            .unwrap();
        };
        insert("European Robin", "Erithacus rubecula", 0.92);

        let tax = [
            (
                "Erithacus rubecula",
                Taxon {
                    class: Some("Aves".to_owned()),
                    order: None,
                    genus: Some("Erithacus".to_owned()),
                    inat_id: Some("12863".to_owned()),
                    birdnet_id: None,
                },
            ),
            (
                "Hyla versicolor",
                Taxon {
                    class: Some("Amphibia".to_owned()),
                    order: None,
                    genus: Some("Hyla".to_owned()),
                    inat_id: Some("23861".to_owned()),
                    birdnet_id: None,
                },
            ),
            (
                "Tettigonia viridissima",
                Taxon {
                    class: Some("Insecta".to_owned()),
                    order: None,
                    genus: Some("Tettigonia".to_owned()),
                    inat_id: Some("132606".to_owned()),
                    birdnet_id: None,
                },
            ),
            (
                "Chainsaw",
                Taxon {
                    class: Some("Anthropogenic".to_owned()),
                    order: None,
                    genus: None,
                    inat_id: None,
                    birdnet_id: None,
                },
            ),
        ];

        // Bird-only database: honest empty state on Wildlife view, no split line on Life list.
        let bird_only_state = AppState::from_connection(conn, std::path::PathBuf::from(":memory:"))
            .with_taxonomy(tax.clone());
        let empty_wl = wildlife_view(&bird_only_state);
        assert!(
            empty_wl.contains("No non-bird wildlife heard yet"),
            "{empty_wl}"
        );
        let bird_ll = lifelist_view(&bird_only_state);
        assert!(!bird_ll.contains("sp-life-split"), "{bird_ll}");

        // Add frog, bush-cricket, and anthropogenic sound.
        bird_only_state.with_db(|c| {
            for (time, com, sci, conf) in [
                ("21:35:00", "Gray Treefrog", "Hyla versicolor", 0.88),
                ("21:36:00", "Gray Treefrog", "Hyla versicolor", 0.91),
                (
                    "21:37:00",
                    "Great Green Bush-Cricket",
                    "Tettigonia viridissima",
                    0.84,
                ),
                ("21:38:00", "Chainsaw", "Chainsaw", 0.80),
            ] {
                c.execute(
                    "INSERT INTO detections (Date, Time, Sci_Name, Com_Name, Confidence, Lat, Lon, Cutoff, Week, Sens, Overlap, File_Name)
                     VALUES ('2026-10-08', ?1, ?2, ?3, ?4, 52.0, 5.0, 0.7, 40, 1.0, 0.0, 'clip.wav')",
                    rusqlite::params![time, sci, com, conf],
                )
                .unwrap();
            }
        });

        let wl = wildlife_view(&bird_only_state);
        assert!(
            wl.contains("Amphibians") && wl.contains("Hyla versicolor"),
            "{wl}"
        );
        assert!(
            wl.contains("Insects") && wl.contains("Tettigonia viridissima"),
            "{wl}"
        );
        assert!(
            wl.contains("/api/v2/species/image/Hyla%20versicolor/file"),
            "photo URL rendered for non-bird wildlife: {wl}"
        );
        assert!(
            !wl.contains("Erithacus rubecula")
                && !wl.contains("Chainsaw")
                && !wl.contains("Fish")
                && !wl.contains("Mammals"),
            "birds, non-animal sounds, and undetected classes must not appear: {wl}"
        );

        let ll = lifelist_view(&bird_only_state);
        assert!(
            ll.contains("<b>1</b> bird ·")
                && ll.contains("<b>2</b> other wildlife")
                && ll.contains("<b>1</b> other sound"),
            "life list separates birds, wildlife, and non-animal sounds cleanly: {ll}"
        );
        assert!(
            ll.contains(r#"<span class="sp-taxon-tag">Amphibian</span>"#),
            "life list recent firsts badge non-bird wildlife: {ll}"
        );
        assert!(
            wl.contains("1 species · 2 detections") && wl.contains("1 species · 1 detection"),
            "wildlife section headers use accurate singular/plural detection wording: {wl}"
        );
    }
}
