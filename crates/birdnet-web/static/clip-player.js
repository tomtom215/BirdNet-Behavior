// One clip player for every page: any `[data-play-src]` button plays its clip,
// a second click on the same button pauses/stops it, and a click on another
// switches cleanly. While a clip is active, a compact floating acoustic dock
// provides scrubbing, bioacoustic playback speed (0.5× / 0.75× / 1× / 1.25×),
// looping for brief calls, and Escape-to-dismiss — without loading any extra
// chrome before the user listens.
//
// Buttons inside the Clips view (`#rc-clips`) are left to that view's own
// dedicated dock. Built purely with DOM APIs + textContent (no innerHTML) and
// same-origin URL verification (CodeQL js/xss-through-dom, dom-sinks.mjs).
(function () {
  "use strict";

  var RATES = [1, 0.5, 0.75, 1.25];
  var RATE_KEY = "bnb-clip-rate";

  var player = null;
  var playingBtn = null;
  // The playing button's own name ("Play Robin, 06:10"), put back when it stops.
  // Each button is named for its clip (UIC-12); writing "Play clip" back would
  // undo that after one listen.
  var playingLabel = null;
  var dock = null;
  var dockEls = null;
  var seeking = false;
  var rateIdx = loadRateIndex();
  var looping = false;

  function loadRateIndex() {
    try {
      var saved = Number(localStorage.getItem(RATE_KEY));
      var idx = RATES.indexOf(saved);
      return idx >= 0 ? idx : 0;
    } catch (e) {
      return 0;
    }
  }

  function saveRate(rate) {
    try { localStorage.setItem(RATE_KEY, String(rate)); } catch (e) { /* private mode */ }
  }

  // `data-play-src` is written as a site-root path, and the base-path rewrite
  // covers HTML attributes it knows about, not this one — so the prefix is
  // added here, as the other scripts do from `<body data-base-path>`.
  function withBase(src) {
    var base = (document.body && document.body.dataset.basePath) || "";
    if (!base || src.charAt(0) !== "/" || src.indexOf(base + "/") === 0) return src;
    return base + src;
  }

  // Only follow same-origin http(s) audio URLs; refuse javascript:, data:, or
  // foreign origins even if an attribute were tampered with in the DOM.
  function safeSameOrigin(raw) {
    if (!raw) return null;
    try {
      var u = new URL(withBase(raw), location.href);
      if (u.origin !== location.origin) return null;
      if (u.protocol !== "http:" && u.protocol !== "https:") return null;
      return u.href;
    } catch (e) {
      return null;
    }
  }

  function fmtTime(sec) {
    if (!isFinite(sec) || sec < 0) return "0:00";
    var total = Math.floor(sec);
    var m = Math.floor(total / 60);
    var s = total % 60;
    return m + ":" + (s < 10 ? "0" : "") + s;
  }

  function formatRate(r) {
    return (r === 1 ? "1" : String(r)) + "×";
  }

  function clipTitleFrom(btn) {
    var label = (btn && btn.getAttribute("aria-label")) || "";
    var clean = label.replace(/^(Play|Pause)\s+/i, "").trim();
    return clean || "Playing clip";
  }

  function syncRowButton(isPlaying) {
    if (!playingBtn) return;
    if (isPlaying) {
      playingBtn.classList.add("playing");
      playingBtn.textContent = "⏸";
      playingBtn.setAttribute(
        "aria-label",
        /^Play /.test(playingLabel || "") ? "Pause " + playingLabel.slice(5) : "Pause clip"
      );
    } else {
      playingBtn.classList.remove("playing");
      playingBtn.textContent = "▶";
      playingBtn.setAttribute("aria-label", playingLabel || "Play clip");
    }
  }

  function syncDockState() {
    if (!dockEls || !player) return;
    var active = !player.paused && !player.ended;
    dockEls.toggle.textContent = active ? "⏸" : "▶";
    dockEls.toggle.setAttribute("aria-label", active ? "Pause clip" : "Resume clip");
    dockEls.toggle.setAttribute("aria-pressed", active ? "true" : "false");
    dockEls.rate.textContent = formatRate(RATES[rateIdx]);
    dockEls.rate.setAttribute(
      "aria-label",
      "Playback speed " + formatRate(RATES[rateIdx]) + ", click to change"
    );
    dockEls.loop.setAttribute("aria-pressed", looping ? "true" : "false");
    dockEls.loop.classList.toggle("is-active", looping);
    if (!seeking) {
      var dur = player.duration;
      var cur = player.currentTime || 0;
      if (isFinite(dur) && dur > 0) {
        dockEls.seek.value = String(Math.round((cur / dur) * 1000));
        dockEls.time.textContent = fmtTime(cur) + " / " + fmtTime(dur);
      } else {
        dockEls.seek.value = "0";
        dockEls.time.textContent = fmtTime(cur);
      }
    }
  }

  function ensureDock() {
    if (dock) return dock;
    var el = document.createElement("div");
    el.id = "bnb-clip-dock";
    el.className = "cp-dock";
    el.setAttribute("role", "region");
    el.setAttribute("aria-label", "Audio clip player");
    el.hidden = true;

    var toggle = document.createElement("button");
    toggle.type = "button";
    toggle.className = "cp-btn cp-toggle";
    toggle.textContent = "⏸";
    toggle.setAttribute("aria-label", "Pause clip");

    var meta = document.createElement("div");
    meta.className = "cp-meta";

    var title = document.createElement("div");
    title.id = "bnb-clip-title";
    title.className = "cp-title";
    title.textContent = "Playing clip";

    var scrubRow = document.createElement("div");
    scrubRow.className = "cp-scrub";

    var seek = document.createElement("input");
    seek.id = "bnb-clip-seek";
    seek.className = "cp-seek";
    seek.type = "range";
    seek.min = "0";
    seek.max = "1000";
    seek.step = "1";
    seek.value = "0";
    seek.setAttribute("aria-label", "Seek audio position");

    var time = document.createElement("span");
    time.id = "bnb-clip-time";
    time.className = "cp-time";
    time.textContent = "0:00";

    scrubRow.appendChild(seek);
    scrubRow.appendChild(time);
    meta.appendChild(title);
    meta.appendChild(scrubRow);

    var controls = document.createElement("div");
    controls.className = "cp-controls";

    var rate = document.createElement("button");
    rate.id = "bnb-clip-rate";
    rate.type = "button";
    rate.className = "cp-btn cp-rate";
    rate.title = "Bioacoustic playback speed";
    rate.textContent = formatRate(RATES[rateIdx]);

    var loop = document.createElement("button");
    loop.id = "bnb-clip-loop";
    loop.type = "button";
    loop.className = "cp-btn cp-loop";
    loop.title = "Loop clip";
    loop.setAttribute("aria-label", "Loop clip");
    loop.setAttribute("aria-pressed", "false");
    loop.textContent = "↻";

    var close = document.createElement("button");
    close.id = "bnb-clip-close";
    close.type = "button";
    close.className = "cp-btn cp-close";
    close.title = "Stop and close player (Esc)";
    close.setAttribute("aria-label", "Close audio player");
    close.textContent = "×";

    controls.appendChild(rate);
    controls.appendChild(loop);
    controls.appendChild(close);

    el.appendChild(toggle);
    el.appendChild(meta);
    el.appendChild(controls);

    toggle.addEventListener("click", function () {
      if (!player || !player.src) return;
      if (player.paused || player.ended) {
        syncRowButton(true);
        player.play().catch(function () { stopCurrent(); });
      } else {
        player.pause();
        syncRowButton(false);
        syncDockState();
      }
    });

    seek.addEventListener("pointerdown", function () { seeking = true; });
    seek.addEventListener("pointerup", function () { seeking = false; });
    seek.addEventListener("input", function () {
      if (!player || !isFinite(player.duration) || player.duration <= 0) return;
      var target = (Number(seek.value) / 1000) * player.duration;
      player.currentTime = target;
      time.textContent = fmtTime(target) + " / " + fmtTime(player.duration);
    });
    seek.addEventListener("change", function () { seeking = false; });

    rate.addEventListener("click", function () {
      rateIdx = (rateIdx + 1) % RATES.length;
      var next = RATES[rateIdx];
      saveRate(next);
      if (player) {
        player.playbackRate = next;
        if ("preservesPitch" in player) player.preservesPitch = true;
      }
      syncDockState();
    });

    loop.addEventListener("click", function () {
      looping = !looping;
      if (player) player.loop = looping;
      syncDockState();
    });

    close.addEventListener("click", function () {
      stopCurrent();
    });

    document.body.appendChild(el);
    dock = el;
    dockEls = { toggle: toggle, title: title, seek: seek, time: time, rate: rate, loop: loop, close: close };
    return dock;
  }

  function stopCurrent() {
    if (player) {
      player.pause();
      try { player.currentTime = 0; } catch (e) { /* unready media */ }
    }
    syncRowButton(false);
    playingBtn = null;
    playingLabel = null;
    if (dock) dock.hidden = true;
  }

  document.addEventListener("keydown", function (e) {
    if (e.key !== "Escape" || !dock || dock.hidden) return;
    // Leave open modal dialogs and command palettes to handle Escape first.
    if (document.querySelector("dialog[open], [role='dialog']:not([hidden])")) return;
    stopCurrent();
  });

  document.addEventListener("click", function (e) {
    var btn = e.target.closest("[data-play-src]");
    if (!btn || btn.closest("#rc-clips")) return;
    e.preventDefault();
    if (btn === playingBtn) {
      stopCurrent();
      return;
    }
    var safeUrl = safeSameOrigin(btn.getAttribute("data-play-src"));
    if (!safeUrl) {
      stopCurrent();
      return;
    }
    stopCurrent();
    if (!player) {
      player = new Audio();
      player.preload = "none";
      player.addEventListener("ended", function () {
        if (!looping) stopCurrent();
      });
      player.addEventListener("error", stopCurrent);
      player.addEventListener("timeupdate", syncDockState);
      player.addEventListener("loadedmetadata", syncDockState);
      player.addEventListener("play", syncDockState);
      player.addEventListener("pause", syncDockState);
    }
    player.src = safeUrl;
    player.loop = looping;
    player.playbackRate = RATES[rateIdx];
    if ("preservesPitch" in player) player.preservesPitch = true;

    // Marked playing before `play()` settles, so a second click in that window
    // stops it rather than starting it again.
    playingBtn = btn;
    playingLabel = btn.getAttribute("aria-label");
    syncRowButton(true);

    ensureDock();
    dockEls.title.textContent = clipTitleFrom(btn);
    dock.hidden = false;
    syncDockState();

    player.play().catch(function () {
      if (playingBtn === btn) stopCurrent();
    });
  });
})();
