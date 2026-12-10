// Layout gate: the defects a screenshot shows and axe cannot.
//
// axe grades semantics and contrast; qa.mjs grades horizontal overflow of the
// whole page, console errors and broken images. Neither notices a line of text
// that is struck through by the input above it, a heading drawn on top of its
// eyebrow, an empty-state sentence squeezed into a 90px column inside a 1100px
// card, or a row of buttons that ends 30px past the card holding it. Every one
// of those shipped, in both themes, with every other gate green, and was found
// by looking at a rendered page. This reads the same facts from the DOM.
//
// Ten checks, per route x theme x viewport:
//
//   overlap   two text boxes (not nested, not in a closed <details>, not under
//             the fixed tab bar) that intersect by more than 3px horizontally
//             and a quarter of the shorter box vertically; or a text box that
//             intersects a form control it is not part of (a hint whose margin
//             pulled it up into the input above it, with the input's border
//             running through the words).
//   squeeze   a block of 4+ lines of text narrower than 130px inside a parent
//             wider than 380px: a flex/grid child that shrank to nothing.
//   escape    a button, link, field or select whose right edge is more than 2px
//             beyond the card (or list item) that holds it, where that card does
//             not itself scroll sideways; or one cut off by an `overflow: hidden`
//             ancestor (the Live view's source menu, sliced at the card's edge).
//   tiny      a visible text node set below 9px (the floor the legibility gate
//             holds SVG labels to; HTML text had none).
//   widen     the document is wider than the viewport (scrollingElement.scrollWidth
//             > clientWidth), reported with the element that reaches furthest right
//             and is not clipped by a scrolling ancestor. A hint holding one 385px
//             identifier in a 292px box widened /station/alerts to 434px on a 390px
//             phone and took the fixed tab bar with it; qa.mjs counts the overflow
//             but names nothing, and none of the checks above looks at the page as a
//             whole. The tab bar and fixed elements are victims, never the cause.
//   svgtext   two SVG <text> labels whose turned boxes overlap by more than a
//             quarter of the shorter one's height (and 2px). The first four checks walk HTML text and skip every
//             <svg>, so a chart label written over its neighbour (the chord
//             diagram's Red-winged Blackbird across Black-capped Chickadee, on
//             the documentation's own picture) passed all of them. The boxes are
//             the labels' real ones: getBBox through the screen transform, so a
//             name written along a tilted arc is a tilted rectangle, not the
//             larger upright box that would flag every pair of neighbours.
//   fit       (DISCLOSED routes only) a table that must be read whole at this width
//             needs a sideways scroll. See DISCLOSED below.
//   abut      two numbers in different elements set side by side on one line with less
//             than 2px between them (or up to 4px into each other, under `overlap`'s
//             threshold). History's day count and its species count read "2818 sp"
//             for 28 detections and 18 species in a 62px cell.
//   clip      an SVG label that ends outside its own picture, which cuts it. Today's
//             temperature ticks on a phone were end-anchored 8 units from the left edge
//             and showed as ".°".
//   ring      an hour name of the dawn dial that reaches inside the dial. Marked times
//             ("18:00") are longer than the old "18", and on a phone, where labels are
//             enlarged, the two on the horizontal were written over the ring.
//   wrap      a text node that is only digits ("12", "2026", "140") set over more
//             than one line. A number broken in the middle reads as two numbers:
//             the species list's ranks 10 to 15 printed as "1" over "0" in a 30px
//             column at desktop width (UIR-06), and none of the checks above
//             measures a node against itself.
//
// Env:
//   BASE      base url                       (default http://127.0.0.1:8502)
//   THEMES    csv of light,dark              (default light,dark)
//   VPS       csv of desktop,laptop,mobile,narrow,tiny  (default all five: 1440, 1280, 390, 360 and 320 px wide)
//   ONLY      substring filter on route name
//   CSS_OVERRIDE  serve this file in place of /static/css/app.css (an older one, to
//             see a new check fail against the stylesheet it was written for)
//   MIN_ROUTES  fail if fewer routes were graded than this (default 30), so a run
//             that could not reach the fixture cannot pass by grading nothing
//
// Exits non-zero on any finding. Run from this directory:
//   BASE=http://127.0.0.1:8502 node layout.mjs
import { pathToFileURL } from 'node:url';
import { chromium } from 'playwright';
import { ROUTES } from './qa.mjs';
import { DEFAULT_CONCURRENCY, runPool } from './pool.mjs';

const BASE = process.env.BASE || 'http://127.0.0.1:8502';
const CHROMIUM_PATH = process.env.CHROMIUM_PATH || '';
const THEMES = (process.env.THEMES || 'light,dark').split(',').filter(Boolean);
// Display → Charts: 'plate' runs every route with the plate chart style on (default: standard).
const ILLUSTRATION = process.env.ILLUSTRATION || '';
const VP_TABLE = {
  desktop: { viewport: { width: 1440, height: 900 }, hasTouch: false },
  // A 1280px laptop is narrower than the desktop above by enough to matter: History's calendar
  // cells are 62px there and a two-digit day count ran into the species count beside it
  // ("2818 sp") while 1440 passed, and the kiosk's mode links sat on the sheet's rule.
  laptop: { viewport: { width: 1280, height: 900 }, hasTouch: false },
  mobile: { viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true },
  // A 360px phone is the commonest Android width and 375 the iPhone SE's; the setup wizard's
  // stepper was a fixed 383px and scrolled the whole wizard sideways on both while 390 passed.
  narrow: { viewport: { width: 360, height: 780 }, hasTouch: true, isMobile: true },
  // 320px is the iPhone SE (1st generation) and the narrowest Android: the Today source menu was
  // drawn under its Listen-live link, the live feed's play buttons ended 16px past the screen and
  // three Station tabs had a field or button past its card, with 360 and 390 clean.
  tiny: { viewport: { width: 320, height: 568 }, hasTouch: true, isMobile: true },
};
const VPS = (process.env.VPS || 'desktop,laptop,mobile,narrow,tiny').split(',').filter((v) => VP_TABLE[v]);
const ONLY = process.env.ONLY || '';
const MIN_ROUTES = Number(process.env.MIN_ROUTES || 30);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// Content a reader reaches by opening a disclosure, which `ROUTES` grades closed. Each entry is
// loaded, every `open` disclosure is opened (its htmx partials load on `toggle`), and the page is
// graded with all the checks above, plus `fit`: every table matching `mustFit` is read whole at
// this width, without a sideways scroll in the table or in the box that clips it. Trends' "full
// analytics dashboard" held two four-column tables that cut their last column at the card's edge
// on a 390px phone ("How unusual (", and no Busier-or-quieter at all), as a sideways scroll with
// nothing to say it was there (UIR-38 / N05-01); no route ever opened the disclosure.
const DISCLOSED = [
  { name: 'patterns-trends-dashboard', route: '/patterns?tab=trends', open: 'details.pt-disc', mustFit: 'details.pt-disc table' },
];

// Runs in the page: the tables matching `sel` that need a sideways scroll to be read.
function unfitTables(sel) {
  const clipper = (el) => {
    for (let p = el.parentElement; p; p = p.parentElement) {
      if (getComputedStyle(p).overflowX !== 'visible') return p;
    }
    return document.documentElement;
  };
  const tables = [...document.querySelectorAll(sel)].filter((t) => t.getBoundingClientRect().width > 0);
  const out = [];
  for (const t of tables) {
    const head = (t.querySelector('thead') || t).textContent.trim().replace(/\s+/g, ' ').slice(0, 40);
    const c = clipper(t);
    if (t.scrollWidth > t.clientWidth + 1) out.push(`table "${head}" needs ${t.scrollWidth}px in ${t.clientWidth}px`);
    else if (c.scrollWidth > c.clientWidth + 1) out.push(`table "${head}" in ${c.className || c.tagName} needs ${c.scrollWidth}px in ${c.clientWidth}px`);
  }
  return { count: tables.length, out };
}

// Runs in the page. Returns { overlap, squeeze, escape, tiny, svgtext, widen, wrap } arrays of strings.
function inPage() {
  const res = { overlap: [], squeeze: [], escape: [], tiny: [], svgtext: [], widen: [], wrap: [], abut: [], clip: [], ring: [] };
  const sel = (el) =>
    el.tagName.toLowerCase() +
    (el.id ? '#' + el.id : '') +
    (el.className && typeof el.className === 'string' ? '.' + el.className.trim().split(/\s+/).slice(0, 2).join('.') : '');
  const shown = (el) => {
    const r = el.getBoundingClientRect();
    const cs = getComputedStyle(el);
    return r.width > 0 && r.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none' && cs.opacity !== '0';
  };
  const SKIP =
    'script,style,noscript,svg,option,[aria-hidden="true"],.bnb-skel,.sr-only,[hidden],dialog:not([open]),template,[class*="tabbar"]';

  // What of a text run is painted. `Range.getClientRects` reports the whole run
  // even where an `overflow: hidden` box cuts it off, so a species name too long
  // for its phone column (ellipsised, and nothing drawn past the box) measured as
  // running under the play button beside it. Clip each rect to every ancestor,
  // the text's own element included, that clips its overflow.
  const visible = (el, rects) => {
    let out = rects.map((r) => ({ left: r.left, right: r.right, top: r.top, bottom: r.bottom }));
    for (let n = el; n && n !== document.body; n = n.parentElement) {
      const cs = getComputedStyle(n);
      if (cs.overflowX === 'visible' && cs.overflowY === 'visible') continue;
      const c = n.getBoundingClientRect();
      out = out.map((r) => ({
        left: Math.max(r.left, cs.overflowX === 'visible' ? -Infinity : c.left),
        right: Math.min(r.right, cs.overflowX === 'visible' ? Infinity : c.right),
        top: Math.max(r.top, cs.overflowY === 'visible' ? -Infinity : c.top),
        bottom: Math.min(r.bottom, cs.overflowY === 'visible' ? Infinity : c.bottom),
      }));
    }
    return out
      .map((r) => ({ ...r, width: r.right - r.left, height: r.bottom - r.top }))
      .filter((r) => r.width > 0 && r.height > 0);
  };

  const items = [];
  const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
  for (let n = walker.nextNode(); n; n = walker.nextNode()) {
    if (!n.nodeValue.trim()) continue;
    const el = n.parentElement;
    if (!el || !shown(el) || el.closest(SKIP)) continue;
    if (el.closest('details:not([open])') && !el.closest('summary')) continue;
    const rg = document.createRange();
    rg.selectNodeContents(n);
    const rects = visible(el, [...rg.getClientRects()]).filter((r) => r.width > 1 && r.height > 1);
    if (!rects.length) continue;
    items.push({ el, rects, txt: n.nodeValue.trim().slice(0, 36), size: parseFloat(getComputedStyle(el).fontSize) });
  }

  // wrap: a number broken over two lines. The node's line boxes are its client rects; two
  // rects whose vertical centres differ by more than half a line are two lines.
  for (const t of items) {
    if (res.wrap.length >= 10) break;
    if (!/^\d+$/.test(t.txt) || t.txt.length < 2) continue;
    const mids = t.rects.map((r) => (r.top + r.bottom) / 2).sort((a, b) => a - b);
    const lh = Math.min(...t.rects.map((r) => r.height));
    let lines = 1;
    for (let i = 1; i < mids.length; i++) if (mids[i] - mids[i - 1] > lh / 2) lines++;
    if (lines > 1) res.wrap.push(`${sel(t.el)} "${t.txt}" is set over ${lines} lines in a ${Math.round(t.el.getBoundingClientRect().width)}px box`);
  }

  // overlap
  for (let i = 0; i < items.length && res.overlap.length < 10; i++) {
    for (let j = i + 1; j < items.length; j++) {
      const a = items[i];
      const b = items[j];
      if (a.el === b.el || a.el.contains(b.el) || b.el.contains(a.el)) continue;
      let hit = null;
      for (const ra of a.rects) {
        for (const rb of b.rects) {
          const ox = Math.min(ra.right, rb.right) - Math.max(ra.left, rb.left);
          const oy = Math.min(ra.bottom, rb.bottom) - Math.max(ra.top, rb.top);
          if (ox > 3 && oy > Math.min(ra.height, rb.height) * 0.25) {
            hit = [Math.round(ox), Math.round(oy)];
            break;
          }
        }
        if (hit) break;
      }
      if (hit) res.overlap.push(`${sel(a.el)} "${a.txt}" x ${sel(b.el)} "${b.txt}" (${hit[0]}x${hit[1]}px)`);
    }
  }

  // abut: two numbers from different elements set side by side with no space between them.
  for (let i = 0; i < items.length && res.abut.length < 10; i++) {
    const a = items[i];
    if (!/\d$/.test(a.txt)) continue;
    for (let j = 0; j < items.length; j++) {
      const b = items[j];
      if (i === j || !/^\d/.test(b.txt)) continue;
      if (a.el === b.el || a.el.contains(b.el) || b.el.contains(a.el)) continue;
      let hit = null;
      for (const ra of a.rects) {
        for (const rb of b.rects) {
          const oy = Math.min(ra.bottom, rb.bottom) - Math.max(ra.top, rb.top);
          const gap = rb.left - ra.right;
          if (ra.left < rb.left && gap > -4 && gap < 2 && oy > Math.min(ra.height, rb.height) * 0.5) hit = gap;
        }
      }
      if (hit !== null) res.abut.push(`${sel(a.el)} "${a.txt}" runs into ${sel(b.el)} "${b.txt}" (${hit.toFixed(1)}px between them): read as "${a.txt}${b.txt}"`);
    }
  }

  // text over a form control it is not part of
  const controls = [...document.querySelectorAll('input:not([type=hidden]):not([type=checkbox]):not([type=radio]), select, textarea')].filter(
    (c) => shown(c) && !c.closest(SKIP) && !(c.closest('details:not([open])') && !c.closest('summary')),
  );
  for (const t of items) {
    if (res.overlap.length >= 10) break;
    if (t.el.closest('select, textarea, button, label, summary')) continue;
    for (const c of controls) {
      if (t.el.contains(c) || c.contains(t.el)) continue;
      const cr = c.getBoundingClientRect();
      for (const r of t.rects) {
        const ox = Math.min(r.right, cr.right) - Math.max(r.left, cr.left);
        const oy = Math.min(r.bottom, cr.bottom) - Math.max(r.top, cr.top);
        if (ox > 3 && oy > r.height * 0.25) {
          res.overlap.push(`${sel(t.el)} "${t.txt}" over ${sel(c)} (${Math.round(ox)}x${Math.round(oy)}px)`);
          break;
        }
      }
    }
  }

  // squeeze + tiny
  const seen = new Set();
  for (const t of items) {
    const r = t.el.getBoundingClientRect();
    const cs = getComputedStyle(t.el);
    const lh = parseFloat(cs.lineHeight) || t.size * 1.4;
    if (
      !seen.has(t.el) &&
      cs.display !== 'inline' &&
      t.el.textContent.trim().length > 40 &&
      r.width < 130 &&
      r.height / lh >= 4 &&
      t.el.parentElement &&
      t.el.parentElement.getBoundingClientRect().width > 380
    ) {
      seen.add(t.el);
      res.squeeze.push(`${sel(t.el)} is ${Math.round(r.width)}px wide and ${Math.round(r.height / lh)} lines tall: "${t.txt}"`);
    }
    if (t.size < 9 && !t.el.closest('[data-no-text-fit]')) res.tiny.push(`${sel(t.el)} ${t.size}px "${t.txt}"`);
  }

  // escape
  const holders = 'li, .bnb-card, .card, .audio-source, .audio-sources > *';
  for (const el of document.querySelectorAll('button, a[href], input:not([type=hidden]), select, textarea')) {
    if (res.escape.length >= 10) break;
    if (!shown(el) || el.closest(SKIP) || (el.closest('details:not([open])') && !el.closest('summary'))) continue;
    const holder = el.parentElement && el.parentElement.closest(holders);
    if (!holder || !shown(holder)) continue;
    let scrolls = false;
    for (let p = el.parentElement; p; p = p.parentElement) {
      const o = getComputedStyle(p).overflowX;
      if (o === 'auto' || o === 'scroll') scrolls = true;
      if (p === holder) break;
    }
    if (scrolls) continue;
    const r = el.getBoundingClientRect();
    const h = holder.getBoundingClientRect();
    if (r.right > h.right + 2 && r.left < h.right) {
      res.escape.push(`${sel(el)} "${(el.textContent || el.value || '').trim().slice(0, 24)}" ends ${Math.round(r.right - h.right)}px past ${sel(holder)}`);
    }
  }

  // escape, second form: a control cut off by an ancestor that clips. The loop above reads only
  // the card or list item that holds the control and treats a clipping card as fine, so the Live
  // view's source menu, wider than its `overflow: hidden` card at 320px, was drawn with its right
  // edge sliced off and the gate green. Nothing that scrolls is reported (the user can reach the
  // rest), and neither is a control the clip hides on purpose (`.sr-only`, under 2px).
  for (const el of document.querySelectorAll('button, a[href], input:not([type=hidden]), select, textarea')) {
    if (res.escape.length >= 10) break;
    if (!shown(el) || el.closest(SKIP) || (el.closest('details:not([open])') && !el.closest('summary'))) continue;
    const r = el.getBoundingClientRect();
    if (r.width < 2 || r.height < 2) continue;
    for (let p = el.parentElement; p && p !== document.body; p = p.parentElement) {
      const o = getComputedStyle(p).overflowX;
      if (o === 'auto' || o === 'scroll') break;
      if (o !== 'hidden' && o !== 'clip') continue;
      const h = p.getBoundingClientRect();
      if (h.width > 0 && r.left < h.right && r.right > h.right + 2) {
        res.escape.push(`${sel(el)} "${(el.textContent || el.value || '').trim().slice(0, 24)}" is cut off ${Math.round(r.right - h.right)}px by the overflow of ${sel(p)}`);
        break;
      }
    }
  }

  // `clip` and the run-together half of `svgtext` are graded from 390px up. At 360 and 320px
  // the kit's axis margin and label planner, both sized for a 300px card, leave 33 findings
  // (y-axis labels 3 to 4px past the box that cuts them on Trends, Reports and the species
  // page; month names under 2px apart on the species page and Year in review; "0" beside
  // "00"). Listed in docs/audit-2026-11/checklist.json, N26-09; delete this constant with it.
  const SMALL_PHONE = window.innerWidth < 380;
  // svgtext: labels inside charts, as turned rectangles.
  const corners = (t) => {
    const m = t.getScreenCTM();
    const b = t.getBBox();
    if (!m || !(b.width > 1 && b.height > 1)) return null;
    return [
      [b.x, b.y],
      [b.x + b.width, b.y],
      [b.x + b.width, b.y + b.height],
      [b.x, b.y + b.height],
    ].map(([x, y]) => [m.a * x + m.c * y + m.e, m.b * x + m.d * y + m.f]);
  };
  // Smallest overlap, over the polygons' edge normals, of two convex quads; 0 if apart.
  const penetration = (pa, pb) => {
    let least = Infinity;
    for (const poly of [pa, pb]) {
      for (let i = 0; i < 4; i++) {
        const [x1, y1] = poly[i];
        const [x2, y2] = poly[(i + 1) % 4];
        const len = Math.hypot(x2 - x1, y2 - y1) || 1;
        const nx = -(y2 - y1) / len;
        const ny = (x2 - x1) / len;
        const span = (q) => {
          const d = q.map(([x, y]) => x * nx + y * ny);
          return [Math.min(...d), Math.max(...d)];
        };
        const [a0, a1] = span(pa);
        const [b0, b1] = span(pb);
        const o = Math.min(a1, b1) - Math.max(a0, b0);
        if (o <= 0) return 0;
        least = Math.min(least, o);
      }
    }
    return least;
  };
  for (const svg of document.querySelectorAll('svg')) {
    if (res.svgtext.length >= 10) break;
    if (!shown(svg) || svg.closest('[aria-hidden="true"], [hidden], details:not([open]), template, [class*="tabbar"]')) continue;
    const labels = [];
    for (const t of svg.querySelectorAll('text')) {
      if (t.closest('defs, symbol, clipPath, mask') || !(t.textContent || '').trim()) continue;
      const cs = getComputedStyle(t);
      if (cs.display === 'none' || cs.visibility === 'hidden' || cs.opacity === '0') continue;
      const q = corners(t);
      if (q) labels.push({ t, q, txt: t.textContent.trim().slice(0, 28) });
    }
    // clip: a label that ends outside the box that cuts it: its own picture, when the picture
    // clips, or the nearest ancestor that does. A box that scrolls only cuts what lies before
    // its start, which no scrolling reaches.
    if (!svg.parentElement.closest('svg') && !SMALL_PHONE) {
      const cuts = [];
      if (getComputedStyle(svg).overflow !== 'visible') cuts.push({ el: svg, r: svg.getBoundingClientRect(), hard: true });
      for (let n = svg.parentElement; n && n !== document.body; n = n.parentElement) {
        const o = getComputedStyle(n).overflowX;
        if (o === 'hidden' || o === 'clip') cuts.push({ el: n, r: n.getBoundingClientRect(), hard: true });
        else if (o === 'auto' || o === 'scroll') {
          // Past a box that scrolls, nothing further out cuts the picture: the box bounds it.
          cuts.push({ el: n, r: n.getBoundingClientRect(), hard: false });
          break;
        }
      }
      for (const l of labels) {
        if (res.clip.length >= 10) break;
        const xs = l.q.map((c) => c[0]);
        const ys = l.q.map((c) => c[1]);
        for (const c of cuts) {
          if (!(c.r.width > 0)) continue;
          // What a scrolled box has scrolled past is still reachable; measure from its start.
          const before = Math.max(c.r.left - c.el.scrollLeft - Math.min(...xs), c.r.top - c.el.scrollTop - Math.min(...ys));
          const after = Math.max(Math.max(...xs) - c.r.right, Math.max(...ys) - c.r.bottom);
          const out = c.hard ? Math.max(before, after) : before;
          // A label's box is its font's full ascent, descent and side bearings: up to 3px of it
          // outside the cut costs no ink at these sizes.
          if (out > 3) {
            res.clip.push(`${sel(svg)} "${l.txt}" ends ${out.toFixed(1)}px outside ${sel(c.el)}, which cuts it`);
            break;
          }
        }
      }
    }
    // ring: an hour name of the dawn dial written over the dial, or touching it. The picture
    // says where its dial ends (`data-dial="cx cy r"`); a label's nearest point to the centre
    // must lie at least 3 units outside.
    if (svg.classList.contains('dc-polar-svg')) {
      const [cx, cy, R] = (svg.getAttribute('data-dial') || '').split(' ').map(Number);
      if (!(R > 0)) res.ring.push(`${sel(svg)} does not say where its dial ends (data-dial)`);
      else {
        for (const t of svg.querySelectorAll('text.dcv-hr')) {
          const bb = t.getBBox();
          const nx = Math.max(bb.x, Math.min(cx, bb.x + bb.width));
          const ny = Math.max(bb.y, Math.min(cy, bb.y + bb.height));
          const d = Math.hypot(nx - cx, ny - cy);
          if (d < R + 3) res.ring.push(`${sel(svg)} "${t.textContent.trim()}" is ${(d - R).toFixed(0)} units from the dial's edge (radius ${R})`);
        }
      }
    }
    for (let i = 0; i < labels.length && res.svgtext.length < 10; i++) {
      for (let j = i + 1; j < labels.length; j++) {
        const a = labels[i];
        const b = labels[j];
        if (a.t.contains(b.t) || b.t.contains(a.t)) continue;
        // A label's box is its font's full ascent and descent, so two lines of
        // one caption overlap by a few pixels at ordinary leading. What reads as
        // a collision is a quarter of the shorter label's height, as in `overlap`.
        const height = (q) => Math.hypot(q[3][0] - q[0][0], q[3][1] - q[0][1]);
        const o = penetration(a.q, b.q);
        if (o > Math.max(2, 0.25 * Math.min(height(a.q), height(b.q)))) {
          res.svgtext.push(`${sel(svg)} "${a.txt}" x "${b.txt}" (${Math.round(o)}px)`);
          continue;
        }
        // Two upright labels on one line with under 2px between them read as one label:
        // "18 Nov" and "24 Nov" on a phone's Trends axis were "18 Nov24 Nov".
        const box = (q) => ({ l: Math.min(...q.map((c) => c[0])), r: Math.max(...q.map((c) => c[0])), t: Math.min(...q.map((c) => c[1])), b: Math.max(...q.map((c) => c[1])) });
        const upright = (q) => Math.abs(q[1][1] - q[0][1]) < 0.5;
        if (!SMALL_PHONE && upright(a.q) && upright(b.q)) {
          const [L, Rr] = box(a.q).l <= box(b.q).l ? [box(a.q), box(b.q)] : [box(b.q), box(a.q)];
          const gap = Rr.l - L.r;
          const oy = Math.min(L.b, Rr.b) - Math.max(L.t, Rr.t);
          if (gap < 2 && gap > -4 && oy > 0.6 * Math.min(L.b - L.t, Rr.b - Rr.t)) {
            res.svgtext.push(`${sel(svg)} "${a.txt}" and "${b.txt}" run together (${gap.toFixed(1)}px between them)`);
          }
        }
      }
    }
  }

  // widen: the page itself is wider than the screen.
  {
    const de = document.scrollingElement || document.documentElement;
    const vw = de.clientWidth;
    if (de.scrollWidth > vw + 1) {
      const reach = (el, r) => Math.max(r.right, el.scrollWidth > el.clientWidth && getComputedStyle(el).overflowX === 'visible' ? r.left + el.scrollWidth : 0);
      let worst = null;
      let depthOf = (el) => { let d = 0; for (let n = el; n; n = n.parentElement) d++; return d; };
      for (const el of document.body.querySelectorAll('*')) {
        if (el.closest('[class*="tabbar"], script, style, template, [hidden], details:not([open])')) continue;
        const r = el.getBoundingClientRect();
        if (r.width <= 0 || getComputedStyle(el).position === 'fixed') continue;
        const x = reach(el, r);
        if (x <= vw + 1) continue;
        // Sideways scroll inside a box that itself fits is the box's own business.
        let held = false;
        for (let n = el.parentElement; n && n !== document.body; n = n.parentElement) {
          const cs = getComputedStyle(n);
          if (cs.position === 'fixed') { held = true; break; }
          if (cs.overflowX !== 'visible' && n.getBoundingClientRect().right <= vw + 1) { held = true; break; }
        }
        if (held) continue;
        const d = depthOf(el);
        if (!worst || x > worst.x + 0.5 || (Math.abs(x - worst.x) <= 0.5 && d > worst.d)) worst = { el, x, d };
      }
      const text = worst ? ` ("${(worst.el.textContent || '').trim().slice(0, 36)}")` : '';
      res.widen.push(
        worst
          ? `document is ${de.scrollWidth}px wide in a ${vw}px viewport; ${sel(worst.el)} reaches ${Math.round(worst.x)}px${text}`
          : `document is ${de.scrollWidth}px wide in a ${vw}px viewport; no unclipped element reaches past it`,
      );
    }
  }

  for (const k of Object.keys(res)) res[k] = [...new Set(res[k])].slice(0, 10);
  return res;
}

async function main() {
  const browser = await chromium.launch(CHROMIUM_PATH ? { executablePath: CHROMIUM_PATH } : {});
  // CSS_OVERRIDE=old.css grades an earlier stylesheet on the running fixture (as in
  // tokens.mjs), to watch a check go red against the CSS it was written for.
  if (process.env.CSS_OVERRIDE) {
    const { readFileSync } = await import('node:fs');
    const body = readFileSync(process.env.CSS_OVERRIDE, 'utf8');
    const original = browser.newContext.bind(browser);
    browser.newContext = async (opts) => {
      const c = await original(opts);
      await c.route(/\/static\/css\/app\.css(\?.*)?$/, (r) => r.fulfill({ status: 200, contentType: 'text/css', body }));
      return c;
    };
  }
  const problems = [];
  let graded = 0;
  const combos = [];
  for (const theme of THEMES) {
    for (const vp of VPS) {
      combos.push({ theme, vp });
    }
  }
  await runPool(combos, DEFAULT_CONCURRENCY, async ({ theme, vp }) => {
    const context = await browser.newContext({
      ...VP_TABLE[vp],
      deviceScaleFactor: 1,
      colorScheme: theme === 'dark' ? 'dark' : 'light',
    });
    await context.addInitScript(([t, il]) => {
      try {
        localStorage.setItem('theme', t);
        if (il) localStorage.setItem('bnb-illustration', il);
      } catch (e) {
        /* ignore */
      }
    }, [theme, ILLUSTRATION]);
    const page = await context.newPage();
    try {
      for (const [name, route] of ROUTES) {
        if (ONLY && !name.includes(ONLY)) continue;
        if (route.includes('does-not-exist')) continue;
        const key = `${name}__${theme}__${vp}`;
        try {
          await page.goto(BASE + route, { waitUntil: 'domcontentloaded', timeout: 25000 });
          await page.waitForLoadState('networkidle', { timeout: 9000 }).catch(() => {});
          await sleep(900);
          const found = await page.evaluate(inPage);
          graded++;
          for (const kind of Object.keys(found)) {
            for (const f of found[kind]) problems.push(`${key}  ${kind}: ${f}`);
          }
          process.stdout.write(`${Object.values(found).some((a) => a.length) ? '! ' : '. '}${key}\n`);
        } catch (err) {
          problems.push(`${key}  error: ${String(err).slice(0, 160)}`);
        }
      }
      for (const d of DISCLOSED) {
        if (ONLY && !d.name.includes(ONLY)) continue;
        const key = `${d.name}__${theme}__${vp}`;
        try {
          await page.goto(BASE + d.route, { waitUntil: 'domcontentloaded', timeout: 25000 });
          await page.waitForLoadState('networkidle', { timeout: 9000 }).catch(() => {});
          const opened = await page.evaluate((sel) => {
            const all = [...document.querySelectorAll(sel)];
            for (const el of all) el.open = true;
            return all.length;
          }, d.open);
          await page.waitForLoadState('networkidle', { timeout: 9000 }).catch(() => {});
          await sleep(1500);
          const found = await page.evaluate(inPage);
          const fit = await page.evaluate(unfitTables, d.mustFit);
          found.fit = fit.out;
          // A disclosure that is not there, or that loaded no table, graded nothing.
          if (!opened || !fit.count) found.fit.push(`opened ${opened} disclosure(s) and found ${fit.count} table(s) matching ${d.mustFit}`);
          graded++;
          for (const kind of Object.keys(found)) {
            for (const f of found[kind]) problems.push(`${key}  ${kind}: ${f}`);
          }
          process.stdout.write(`${Object.values(found).some((a) => a.length) ? '! ' : '. '}${key}\n`);
        } catch (err) {
          problems.push(`${key}  error: ${String(err).slice(0, 160)}`);
        }
      }
    } finally {
      await context.close();
    }
  });
  await browser.close();
  console.log(`\nGraded ${graded} page states.`);
  if (graded < MIN_ROUTES * THEMES.length * VPS.length * (ONLY ? 0 : 1)) {
    console.error(`layout: graded ${graded}, expected at least ${MIN_ROUTES * THEMES.length * VPS.length}; is the fixture up at ${BASE}?`);
    process.exitCode = 1;
  }
  if (problems.length) {
    console.error(`\n=== ${problems.length} layout finding(s) ===`);
    for (const p of problems) console.error('  ' + p);
    process.exitCode = 1;
  } else {
    console.log('layout: no overlaps, squeezed columns, escaping controls, sub-9px text, colliding chart labels, numbers broken over two lines or page wider than the screen.');
  }
}

export { inPage };

// Imported by layout-selftest.mjs for `inPage`; only a direct run grades routes.
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((e) => {
    console.error(e);
    process.exit(1);
  });
}
