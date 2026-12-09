/* Morpheus Landing Page Runtime
 * 1. Live HUD clock, accessible WAI-ARIA install tabs, clipboard copy
 * 2. Real Morpheus TUI screencast chapter navigation, progress bar & pause control
 * 3. Layered 4-plane 3D Hero Diorama:
 *    - Layer 1 (#morpheus-entity-canvas): Truth-inspired cosmic entity silhouette,
 *      writhing tendrils, concentric chest gate & serene downward-gazing glowing eyes
 *    - Layer 2 (#hero-wordmark): 3D parallax-coupled MORPHEUS mixed display title
 *    - Layer 3 (#morpheus-canvas): WebGPU-accelerated 3D cupped particle hand (hand-cloud.bin)
 *      with a depth-defined front pass plus an additive x-ray pass, cradling a giant
 *      floating 4D Pentachoron (regular 5-cell) with orbital ribbons.
 */

(() => {
  "use strict";

  const reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)");

  // ---------------------------------------------------------------------------
  // 1. Live HUD Clock
  // ---------------------------------------------------------------------------
  const clockEl = document.getElementById("hud-clock");
  function updateClock() {
    if (!clockEl) return;
    const now = new Date();
    const hh = String(now.getHours()).padStart(2, "0");
    const mm = String(now.getMinutes()).padStart(2, "0");
    const ss = String(now.getSeconds()).padStart(2, "0");
    clockEl.textContent = `${hh}:${mm}:${ss}`;
  }
  updateClock();
  setInterval(updateClock, 1000);

  // ---------------------------------------------------------------------------
  // 2. Accessible WAI-ARIA Tabs (install console)
  // ---------------------------------------------------------------------------
  document.querySelectorAll("[data-tabs]").forEach((root) => {
    const tablist = root.querySelector('[role="tablist"]');
    if (!tablist) return;
    const tabs = Array.from(tablist.querySelectorAll('[role="tab"]'));
    const panels = tabs.map((t) =>
      root.querySelector(`[role="tabpanel"][aria-labelledby="${t.id}"]`)
    );

    function activate(index, focusTab) {
      tabs.forEach((tab, i) => {
        const selected = i === index;
        tab.setAttribute("aria-selected", String(selected));
        tab.tabIndex = selected ? 0 : -1;
        const panel = panels[i];
        if (panel) {
          if (selected) panel.removeAttribute("hidden");
          else panel.setAttribute("hidden", "until-found");
        }
      });
      if (focusTab && tabs[index]) {
        tabs[index].focus();
        tabs[index].scrollIntoView({ block: "nearest", inline: "nearest" });
      }
    }

    tabs.forEach((tab, index) => {
      tab.addEventListener("click", () => activate(index, false));
      tab.addEventListener("keydown", (event) => {
        let next = null;
        if (event.key === "ArrowRight") next = (index + 1) % tabs.length;
        else if (event.key === "ArrowLeft") next = (index - 1 + tabs.length) % tabs.length;
        else if (event.key === "Home") next = 0;
        else if (event.key === "End") next = tabs.length - 1;
        if (next !== null) {
          event.preventDefault();
          activate(next, true);
        }
      });

      const panel = panels[index];
      if (panel) {
        panel.addEventListener("beforematch", () => activate(index, false));
      }
    });
  });

  // ---------------------------------------------------------------------------
  // 3. Copy-to-Clipboard Buttons
  // ---------------------------------------------------------------------------
  document.querySelectorAll("[data-copy]").forEach((btn) => {
    let resetTimer = null;
    btn.addEventListener("click", async () => {
      const text = btn.getAttribute("data-copy") || "";
      try {
        await navigator.clipboard.writeText(text);
      } catch {
        const area = document.createElement("textarea");
        area.value = text;
        area.style.position = "fixed";
        area.style.opacity = "0";
        document.body.appendChild(area);
        area.select();
        document.execCommand("copy");
        area.remove();
      }
      btn.textContent = "Copied";
      btn.dataset.copied = "true";
      clearTimeout(resetTimer);
      resetTimer = setTimeout(() => {
        btn.textContent = "Copy";
        delete btn.dataset.copied;
      }, 1800);
    });
  });

  // ---------------------------------------------------------------------------
  // 4. Real Morpheus TUI Screencast Player & Chapter Navigation
  // ---------------------------------------------------------------------------
  const demoVideo = document.getElementById("tui-demo-video");
  const demoToggle = document.getElementById("tui-video-toggle");
  const demoTime = document.getElementById("tui-demo-time");
  const demoBar = document.getElementById("tui-demo-bar");
  const chapterBtns = Array.from(document.querySelectorAll(".chapter-btn[data-seek]"));
  const chaptersEl = document.querySelector(".pane-chapters");

  if (demoVideo) {
    let userPaused = reducedMotion.matches;
    if (reducedMotion.matches) {
      demoVideo.pause();
      if (demoToggle) demoToggle.textContent = "Play";
    }

    const chapterTimes = chapterBtns.map((b) => parseFloat(b.getAttribute("data-seek") || "0"));
    let lastActiveIdx = 0;

    function syncVideoUi() {
      const t = demoVideo.currentTime || 0;
      const dur = demoVideo.duration || 0;
      if (demoTime) {
        const mins = Math.floor(t / 60);
        const secs = Math.floor(t % 60);
        demoTime.textContent = `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
      }
      if (demoBar && dur > 0) {
        demoBar.style.inlineSize = `${Math.min(100, (t / dur) * 100).toFixed(2)}%`;
      }
      let activeIdx = 0;
      for (let i = 0; i < chapterTimes.length; i++) {
        if (t + 0.15 >= chapterTimes[i]) activeIdx = i;
      }
      chapterBtns.forEach((btn, i) => {
        const active = i === activeIdx;
        btn.classList.toggle("is-active", active);
        if (active) btn.setAttribute("aria-current", "true");
        else btn.removeAttribute("aria-current");
      });
      if (activeIdx !== lastActiveIdx) {
        lastActiveIdx = activeIdx;
        const activeBtn = chapterBtns[activeIdx];
        if (activeBtn && chaptersEl && chaptersEl.scrollWidth > chaptersEl.clientWidth + 1) {
          const target =
            activeBtn.offsetLeft - (chaptersEl.clientWidth - activeBtn.offsetWidth) / 2;
          chaptersEl.scrollTo({
            left: Math.max(0, target),
            behavior: reducedMotion.matches ? "auto" : "smooth",
          });
        }
      }
      if (demoToggle) {
        demoToggle.textContent = demoVideo.paused ? "Play" : "Pause";
      }
    }

    demoVideo.addEventListener("timeupdate", syncVideoUi);
    demoVideo.addEventListener("play", syncVideoUi);
    demoVideo.addEventListener("pause", syncVideoUi);

    chapterBtns.forEach((btn) => {
      btn.addEventListener("click", () => {
        const target = parseFloat(btn.getAttribute("data-seek") || "0");
        demoVideo.currentTime = target;
        userPaused = false;
        const p = demoVideo.play();
        if (p && typeof p.catch === "function") p.catch(() => {});
        syncVideoUi();
      });
    });

    if (demoToggle) {
      demoToggle.addEventListener("click", () => {
        if (demoVideo.paused) {
          userPaused = false;
          const p = demoVideo.play();
          if (p && typeof p.catch === "function") p.catch(() => {});
        } else {
          userPaused = true;
          demoVideo.pause();
        }
        syncVideoUi();
      });
    }

    if ("IntersectionObserver" in window) {
      new IntersectionObserver(
        ([entry]) => {
          if (entry.isIntersecting) {
            if (!userPaused) {
              const p = demoVideo.play();
              if (p && typeof p.catch === "function") p.catch(() => {});
            }
          } else {
            demoVideo.pause();
          }
        },
        { threshold: 0.15 }
      ).observe(demoVideo);
    }

    syncVideoUi();
  }

  // ---------------------------------------------------------------------------
  // 5. Layered 3D Diorama: Cosmic Entity + Parallax Title + 3D Hand + 4D Pentachoron
  // ---------------------------------------------------------------------------
  const canvas = document.getElementById("morpheus-canvas");
  const entityCanvas = document.getElementById("morpheus-entity-canvas");
  const wordmarkEl = document.getElementById("hero-wordmark");
  const toggleBtn = document.getElementById("sculpture-toggle");
  if (!canvas) return;

  // The entity canvas is claimed by WebGPU when available. Only fall back to a
  // 2D context (which would permanently lock the canvas) if WebGPU cannot init.
  let entityCtx = null;
  function ensureEntity2D() {
    if (!entityCanvas) return null;
    if (!entityCtx) entityCtx = entityCanvas.getContext("2d");
    return entityCtx;
  }

  // Deterministic PRNG for aura mist, cosmic entity particles & 4D pentachoron distribution
  let seed = 0x51f29a3b;
  function rand() {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  }

  // ---- Pre-seeded Cosmic Entity (FMAB Truth + Orb Framing) Geometry ----
  // 12 graceful, asymmetrical rising ink-wash wisps radiating behind the entity
  const TENDRILS = [
    // Left plumes (commanding organic upward/outward reach, varied lengths & lush tapered widths)
    { side: -1, ox: -0.052, oy: 0.36, ang: -2.28, len: 0.43, w: 0.027, amp: 0.068, freq: 1.15, spd: 0.28, ph: 0.4, curl: 0.72 },
    { side: -1, ox: -0.092, oy: 0.42, ang: -2.62, len: 0.55, w: 0.035, amp: 0.080, freq: 1.00, spd: 0.24, ph: 1.8, curl: -0.58 },
    { side: -1, ox: -0.135, oy: 0.49, ang: -2.92, len: 0.60, w: 0.038, amp: 0.085, freq: 0.92, spd: 0.21, ph: 3.1, curl: 0.65 },
    { side: -1, ox: -0.170, oy: 0.57, ang: 2.94,  len: 0.49, w: 0.028, amp: 0.062, freq: 1.10, spd: 0.26, ph: 4.5, curl: -0.52 },
    { side: -1, ox: -0.080, oy: 0.31, ang: -1.96, len: 0.36, w: 0.019, amp: 0.052, freq: 1.30, spd: 0.32, ph: 2.3, curl: 0.78 },
    { side: -1, ox: -0.195, oy: 0.64, ang: 2.66,  len: 0.38, w: 0.021, amp: 0.050, freq: 1.05, spd: 0.23, ph: 5.4, curl: -0.46 },
    // Right plumes (asymmetric counterpoint)
    { side: 1, ox: 0.052, oy: 0.36, ang: -0.86, len: 0.42, w: 0.027, amp: 0.066, freq: 1.12, spd: 0.27, ph: 1.1, curl: -0.70 },
    { side: 1, ox: 0.092, oy: 0.42, ang: -0.52, len: 0.56, w: 0.035, amp: 0.078, freq: 0.98, spd: 0.23, ph: 2.7, curl: 0.60 },
    { side: 1, ox: 0.135, oy: 0.49, ang: -0.22, len: 0.61, w: 0.038, amp: 0.082, freq: 0.95, spd: 0.20, ph: 4.0, curl: -0.64 },
    { side: 1, ox: 0.170, oy: 0.57, ang: 0.20,  len: 0.48, w: 0.028, amp: 0.060, freq: 1.14, spd: 0.25, ph: 5.2, curl: 0.50 },
    { side: 1, ox: 0.080, oy: 0.30, ang: -1.18, len: 0.35, w: 0.019, amp: 0.050, freq: 1.28, spd: 0.31, ph: 0.8, curl: -0.76 },
    { side: 1, ox: 0.195, oy: 0.64, ang: 0.48,  len: 0.37, w: 0.021, amp: 0.048, freq: 1.08, spd: 0.22, ph: 3.6, curl: 0.48 },
  ];

  // Fine sculptural point-cloud rim & shoulder mist particles (matching the 3D hand's exact particle language!)
  const ENTITY_RIM_PTS = [];
  for (let i = 0; i < 950; i++) {
    // Head silhouette mist: ultra-fine luminous dust hugging temples, crown & jawline (NO heavy chin beard!)
    const a = rand() * Math.PI * 2;
    const radial = 0.90 + Math.pow(rand(), 0.55) * 0.13;
    ENTITY_RIM_PTS.push({
      zone: 0,
      u: a,
      v: radial,
      jitterX: (rand() - 0.5) * 0.009,
      jitterY: (rand() - 0.5) * 0.009,
      size: 0.52 + rand() * 0.85,
      phase: rand() * Math.PI * 2,
      warm: rand(),
    });
  }
  for (let i = 0; i < 1100; i++) {
    // Sweeping cosmic shoulders & upper mantle dissolving into fine lavender/chartreuse mist
    const u = rand() * 2 - 1;
    const v = Math.pow(rand(), 1.45); // concentrated cleanly near the upper shoulder ridge
    ENTITY_RIM_PTS.push({
      zone: 1,
      u,
      v,
      jitterX: (rand() - 0.5) * 0.014,
      jitterY: (rand() - 0.5) * 0.014,
      size: 0.58 + rand() * 1.05,
      phase: rand() * Math.PI * 2,
      warm: rand(),
    });
  }
  for (let i = 0; i < 420; i++) {
    // Fine ink-and-starlight sparks drifting off curling tendril tips
    ENTITY_RIM_PTS.push({
      zone: 2,
      u: Math.floor(rand() * TENDRILS.length),
      v: 0.25 + rand() * 0.88,
      jitterX: (rand() - 0.5) * 0.038,
      jitterY: (rand() - 0.5) * 0.038,
      size: 0.55 + rand() * 1.15,
      phase: rand() * Math.PI * 2,
      warm: rand(),
    });
  }

  function evalTendrilSpine(tr, f, ox, oy, len, t, S) {
    const dx = Math.cos(tr.ang), dy = Math.sin(tr.ang);
    const nx = -dy, ny = dx;
    const wave =
      Math.sin(f * Math.PI * tr.freq - t * tr.spd * 2.0 + tr.ph) * tr.amp * S * Math.pow(f, 1.2) +
      Math.cos(f * Math.PI * (tr.freq * 1.65) + t * tr.spd * 1.3 + tr.ph) * tr.amp * S * 0.26 * f * f;
    // Graceful calligraphic tip curl (like flowing ink tendrils, never straight sticks!)
    const tipCurl = Math.pow(Math.max(0, (f - 0.55) / 0.45), 2.1) * tr.curl * 0.055 * S;
    const arch = -Math.sin(f * Math.PI) * 0.024 * S;
    return [
      ox + dx * len * f + nx * (wave + tipCurl),
      oy + dy * len * f + ny * (wave + tipCurl) + arch,
    ];
  }

  function computeEntityFrame(w, h, camYaw, camPitch, scroll, t) {
    const aspect = w / h;
    const isPortrait = aspect < 0.78;
    const S = isPortrait ? Math.min(w * 1.16, h * 0.76) : Math.min(h * 0.96, w * 0.72);
    const baseCx = w * 0.5;
    const baseCy = isPortrait ? h * 0.045 : h * 0.015;
    const scrollShift = scroll * h * 0.08;

    const yawTotal = camYaw + Math.sin(t * 0.30) * 0.022;
    const pitchTotal = camPitch + scroll * 0.08;
    const yawS = Math.sin(yawTotal);
    const pitchS = Math.sin(pitchTotal);
    const breathY = Math.sin(t * 0.65) * S * 0.0055;

    const bodyDx = -yawS * S * 0.060;
    const bodyDy = -pitchS * S * 0.044 - scrollShift * 0.85 + breathY;

    // Project exact 3D pentachoron center onto screen space so the chest eye pupil
    // stays hypnotically locked onto the floating 4D pentachoron at every orbit angle.
    const px0 = -0.02;
    const py0 = -0.17 + Math.sin(t * 1.25) * 0.020 + scroll * 0.04;
    const pz0 = 0.50;
    const rX = px0;
    const rY = py0 + 0.22;
    const rZ = pz0 + 0.68;
    const cy = Math.cos(yawTotal), sy = yawS;
    const cp = Math.cos(pitchTotal), sp = pitchS;
    const prX = rX * cy + rZ * sy;
    const prZ = -rX * sy + rZ * cy;
    const p2Y = rY * cp - prZ * sp - 0.22;
    const p2Z = rY * sp + prZ * cp - 0.68;
    const zView = Math.max(0.4, 2.94 - p2Z);
    const portraitZoom = Math.max(0.52, Math.min(1.0, aspect * 1.12));
    const fovScale = 1.48 * portraitZoom;
    const ndcX = (prX / (zView * aspect)) * fovScale;
    const aspT = Math.max(0, Math.min(1, (aspect - 0.55) / 0.45));
    const aspS = aspT * aspT * (3 - 2 * aspT);
    const ndcY = (p2Y / zView) * fovScale + (0.20 + (0.04 - 0.20) * aspS);
    const pentaScreenX = (ndcX * 0.5 + 0.5) * w;
    const pentaScreenY = (0.5 - ndcY * 0.5) * h;

    const gateScreenX = baseCx + bodyDx;
    const gateScreenY = baseCy + bodyDy + 0.525 * S;
    const chestPupilDx = Math.tanh((pentaScreenX - gateScreenX) / (0.14 * S)) * 0.036 * S;
    const chestPupilDy = Math.tanh((pentaScreenY - gateScreenY) / (0.19 * S)) * 0.068 * S;

    return {
      w, h, aspect, isPortrait, S, baseCx, baseCy, scrollShift, yawS, pitchS,
      camYaw, dpr: 1,
      tendrilDx: -yawS * S * 0.128,
      tendrilDy: -pitchS * S * 0.082 - scrollShift * 0.65 + breathY,
      bodyDx,
      bodyDy,
      faceDx: yawS * S * 0.002,
      faceDy: -pitchS * S * 0.018 - scrollShift * 0.88 + breathY,
      glowX: baseCx + yawS * S * 0.055,
      glowY: baseCy + S * (isPortrait ? 0.50 : 0.53) + pitchS * S * 0.04 - scrollShift + breathY,
      chestPupilDx,
      chestPupilDy,
    };
  }

  // -----------------------------------------------------------------------
  // 1A. Silky Atmospheric Ink-Wash Tendrils (quadraticCurveTo smoothing,
  //     zero per-frame gradient allocations, no harsh wireframe pipe outlines)
  // -----------------------------------------------------------------------
  const TENDRIL_STEPS_2D = 10;
  const _spineX = new Float32Array(TENDRIL_STEPS_2D + 1);
  const _spineY = new Float32Array(TENDRIL_STEPS_2D + 1);
  const _leftX = new Float32Array(TENDRIL_STEPS_2D + 1);
  const _leftY = new Float32Array(TENDRIL_STEPS_2D + 1);
  const _rightX = new Float32Array(TENDRIL_STEPS_2D + 1);
  const _rightY = new Float32Array(TENDRIL_STEPS_2D + 1);

  function traceSmooth(ctx, xs, ys, steps, reverse) {
    if (!reverse) {
      for (let s = 1; s < steps; s++) {
        const mx = (xs[s] + xs[s + 1]) * 0.5;
        const my = (ys[s] + ys[s + 1]) * 0.5;
        ctx.quadraticCurveTo(xs[s], ys[s], mx, my);
      }
      ctx.lineTo(xs[steps], ys[steps]);
    } else {
      for (let s = steps - 1; s > 0; s--) {
        const mx = (xs[s] + xs[s - 1]) * 0.5;
        const my = (ys[s] + ys[s - 1]) * 0.5;
        ctx.quadraticCurveTo(xs[s], ys[s], mx, my);
      }
      ctx.lineTo(xs[0], ys[0]);
    }
  }

  function drawEntityTendrils2D(ctx, f, t) {
    const { S, baseCx, baseCy, tendrilDx, tendrilDy } = f;
    const steps = TENDRIL_STEPS_2D;
    ctx.save();
    ctx.lineCap = "round";
    ctx.lineJoin = "round";
    for (let ti = 0; ti < TENDRILS.length; ti++) {
      const tr = TENDRILS[ti];
      const ox = baseCx + tendrilDx + tr.ox * S;
      const oy = baseCy + tendrilDy + tr.oy * S;
      const len = tr.len * S;

      for (let s = 0; s <= steps; s++) {
        const sp = evalTendrilSpine(tr, s / steps, ox, oy, len, t, S);
        _spineX[s] = sp[0];
        _spineY[s] = sp[1];
      }

      for (let s = 0; s <= steps; s++) {
        const u = s / steps;
        const iPrev = s > 0 ? s - 1 : 0;
        const iNext = s < steps ? s + 1 : steps;
        const tx = _spineX[iNext] - _spineX[iPrev];
        const ty = _spineY[iNext] - _spineY[iPrev];
        const tLen = Math.hypot(tx, ty) || 1;
        const nx = -ty / tLen;
        const ny = tx / tLen;
        // Smooth organic taper: broad smoky base dissolving to a hairline wisp
        const taper = Math.pow(1.0 - u, 1.35);
        const halfW = tr.w * S * 0.72 * taper;
        _leftX[s] = _spineX[s] + nx * halfW;
        _leftY[s] = _spineY[s] + ny * halfW;
        _rightX[s] = _spineX[s] - nx * halfW;
        _rightY[s] = _spineY[s] - ny * halfW;
      }

      // Tapered smoky outer aura polygon (tapering cleanly to 0 at tip, zero blunt sausage ends!)
      ctx.beginPath();
      ctx.moveTo(_spineX[0] + (_leftX[0] - _spineX[0]) * 1.8, _spineY[0] + (_leftY[0] - _spineY[0]) * 1.8);
      for (let s = 1; s < steps; s++) {
        const ax = _spineX[s] + (_leftX[s] - _spineX[s]) * 1.8;
        const ay = _spineY[s] + (_leftY[s] - _spineY[s]) * 1.8;
        const nx = _spineX[s + 1] + (_leftX[s + 1] - _spineX[s + 1]) * 1.8;
        const ny = _spineY[s + 1] + (_leftY[s + 1] - _spineY[s + 1]) * 1.8;
        ctx.quadraticCurveTo(ax, ay, (ax + nx) * 0.5, (ay + ny) * 0.5);
      }
      ctx.lineTo(_spineX[steps], _spineY[steps]);
      for (let s = steps - 1; s > 0; s--) {
        const ax = _spineX[s] + (_rightX[s] - _spineX[s]) * 1.8;
        const ay = _spineY[s] + (_rightY[s] - _spineY[s]) * 1.8;
        const px = _spineX[s - 1] + (_rightX[s - 1] - _spineX[s - 1]) * 1.8;
        const py = _spineY[s - 1] + (_rightY[s - 1] - _spineY[s - 1]) * 1.8;
        ctx.quadraticCurveTo(ax, ay, (ax + px) * 0.5, (ay + py) * 0.5);
      }
      ctx.closePath();
      ctx.fillStyle = ti % 3 === 0 ? "rgba(182, 168, 248, 0.05)" : "rgba(128, 108, 214, 0.055)";
      ctx.fill();

      // Smooth tapered obsidian-violet ink wisp (razor-fine tip dissolving into void)
      ctx.beginPath();
      ctx.moveTo(_leftX[0], _leftY[0]);
      traceSmooth(ctx, _leftX, _leftY, steps, false);
      traceSmooth(ctx, _rightX, _rightY, steps, true);
      ctx.closePath();
      ctx.fillStyle = "rgba(14, 12, 26, 0.72)";
      ctx.fill();

      // Whisper-fine tapered inner core wisp (fades cleanly to razor point)
      ctx.beginPath();
      ctx.moveTo(_spineX[0] + (_leftX[0] - _spineX[0]) * 0.22, _spineY[0] + (_leftY[0] - _spineY[0]) * 0.22);
      for (let s = 1; s < steps; s++) {
        const ax = _spineX[s] + (_leftX[s] - _spineX[s]) * 0.22;
        const ay = _spineY[s] + (_leftY[s] - _spineY[s]) * 0.22;
        const nx = _spineX[s + 1] + (_leftX[s + 1] - _spineX[s + 1]) * 0.22;
        const ny = _spineY[s + 1] + (_leftY[s + 1] - _spineY[s + 1]) * 0.22;
        ctx.quadraticCurveTo(ax, ay, (ax + nx) * 0.5, (ay + ny) * 0.5);
      }
      ctx.lineTo(_spineX[steps], _spineY[steps]);
      for (let s = steps - 1; s > 0; s--) {
        const ax = _spineX[s] + (_rightX[s] - _spineX[s]) * 0.22;
        const ay = _spineY[s] + (_rightY[s] - _spineY[s]) * 0.22;
        const px = _spineX[s - 1] + (_rightX[s - 1] - _spineX[s - 1]) * 0.22;
        const py = _spineY[s - 1] + (_rightY[s - 1] - _spineY[s - 1]) * 0.22;
        ctx.quadraticCurveTo(ax, ay, (ax + px) * 0.5, (ay + py) * 0.5);
      }
      ctx.closePath();
      ctx.fillStyle = ti % 2 === 0 ? "rgba(196, 181, 253, 0.09)" : "rgba(231, 246, 59, 0.06)";
      ctx.fill();
    }
    ctx.restore();
  }

  // -----------------------------------------------------------------------
  // 1B. Soft Celestial Aura Halo Behind Entity & Pentachoron
  // -----------------------------------------------------------------------
  function drawEntityHalo2D(ctx, f) {
    const { w, h, S, glowX, glowY } = f;

    const halo = ctx.createRadialGradient(glowX, glowY, S * 0.03, glowX, glowY, S * 0.56);
    halo.addColorStop(0.0, "rgba(231, 246, 59, 0.16)");
    halo.addColorStop(0.32, "rgba(196, 181, 253, 0.13)");
    halo.addColorStop(0.68, "rgba(92, 74, 168, 0.045)");
    halo.addColorStop(1.0, "rgba(0, 0, 0, 0.0)");
    ctx.fillStyle = halo;
    ctx.fillRect(0, 0, w, h);
  }

  // -----------------------------------------------------------------------
  // 1C. Sculpted Obsidian Cosmic Entity Silhouette (Zero Vector Outlines!)
  //     Refined Orb/Truth proportions: tapered anime jawline, slender neck,
  //     broad stately shoulders melting invisibly into pitch-black void.
  // -----------------------------------------------------------------------
  function drawEntityBase2D(ctx, f, t) {
    const { S, baseCx, baseCy, bodyDx, bodyDy, glowX, glowY, faceDx, faceDy, yawS, camYaw } = f;
    const bx = baseCx + bodyDx;
    const by = baseCy + bodyDy;

    const drawShouldersPath = () => {
      ctx.beginPath();
      ctx.moveTo(bx - 0.044 * S, by + 0.300 * S);
      ctx.bezierCurveTo(
        bx - 0.085 * S, by + 0.352 * S,
        bx - 0.235 * S, by + 0.382 * S,
        bx - 0.320 * S, by + 0.468 * S
      );
      ctx.bezierCurveTo(
        bx - 0.372 * S, by + 0.555 * S,
        bx - 0.395 * S, by + 0.740 * S,
        bx - 0.380 * S, by + 1.050 * S
      );
      ctx.lineTo(bx + 0.380 * S, by + 1.050 * S);
      ctx.bezierCurveTo(
        bx + 0.395 * S, by + 0.740 * S,
        bx + 0.372 * S, by + 0.555 * S,
        bx + 0.320 * S, by + 0.468 * S
      );
      ctx.bezierCurveTo(
        bx + 0.235 * S, by + 0.382 * S,
        bx + 0.085 * S, by + 0.352 * S,
        bx + 0.044 * S, by + 0.300 * S
      );
      ctx.closePath();
    };

    const drawHeadPath = () => {
      // Refined sleek anime-sculptural cranium + tapered regal cheekbones & chin (inspired by Orb + Truth)
      ctx.beginPath();
      ctx.moveTo(bx, by + 0.094 * S);
      ctx.bezierCurveTo(
        bx + 0.074 * S, by + 0.094 * S,
        bx + 0.104 * S, by + 0.148 * S,
        bx + 0.096 * S, by + 0.218 * S
      );
      ctx.bezierCurveTo(
        bx + 0.088 * S, by + 0.270 * S,
        bx + 0.052 * S, by + 0.318 * S,
        bx,             by + 0.342 * S
      );
      ctx.bezierCurveTo(
        bx - 0.052 * S, by + 0.318 * S,
        bx - 0.088 * S, by + 0.270 * S,
        bx - 0.096 * S, by + 0.218 * S
      );
      ctx.bezierCurveTo(
        bx - 0.104 * S, by + 0.148 * S,
        bx - 0.074 * S, by + 0.094 * S,
        bx,             by + 0.094 * S
      );
      ctx.closePath();
    };

    // Soft backlit glow hugging the entity's shoulders & cranium from behind (replaces harsh stroke!)
    ctx.save();
    ctx.filter = `blur(${Math.round(10 * f.dpr)}px)`;
    drawShouldersPath();
    const shAuraGrad = ctx.createLinearGradient(bx, by + 0.31 * S, bx, by + 0.68 * S);
    shAuraGrad.addColorStop(0.0, "rgba(214, 202, 255, 0.26)");
    shAuraGrad.addColorStop(0.55, "rgba(165, 146, 240, 0.10)");
    shAuraGrad.addColorStop(1.0, "rgba(0, 0, 0, 0.0)");
    ctx.strokeStyle = shAuraGrad;
    ctx.lineWidth = 4.5 * f.dpr;
    ctx.stroke();

    drawHeadPath();
    const headAuraGrad = ctx.createLinearGradient(bx, by + 0.10 * S, bx, by + 0.34 * S);
    headAuraGrad.addColorStop(0.0, "rgba(182, 168, 248, 0.18)");
    headAuraGrad.addColorStop(0.65, "rgba(218, 208, 255, 0.28)");
    headAuraGrad.addColorStop(1.0, "rgba(231, 246, 59, 0.38)");
    ctx.strokeStyle = headAuraGrad;
    ctx.lineWidth = 4.0 * f.dpr;
    ctx.stroke();
    ctx.restore();

    // Fill shoulders/torso with pure obsidian core + lush upward Orb illumination + seamless bottom fade
    ctx.save();
    drawShouldersPath();
    ctx.fillStyle = "#030306";
    ctx.fill();
    ctx.clip();

    // Upward chiaroscuro illumination from the giant glowing 4D pentachoron onto chest, collar & shoulders
    const chestLight = ctx.createRadialGradient(glowX, glowY, S * 0.02, glowX, glowY - S * 0.05, S * 0.42);
    chestLight.addColorStop(0.0, "rgba(231, 246, 59, 0.19)");
    chestLight.addColorStop(0.28, "rgba(196, 181, 253, 0.18)");
    chestLight.addColorStop(0.62, "rgba(105, 86, 185, 0.06)");
    chestLight.addColorStop(1.0, "rgba(0, 0, 0, 0.0)");
    ctx.fillStyle = chestLight;
    ctx.fillRect(bx - 0.44 * S, by + 0.28 * S, 0.88 * S, 0.78 * S);

    // Recessed FMAB Truth chest eye socket dead-centered on the obsidian torso
    // (static socket baked here; live pentachoron-tracking iris/pupil drawn per frame).
    const gateX = bx;
    const gateY = by + 0.525 * S;
    ctx.save();
    ctx.beginPath();
    ctx.moveTo(gateX, gateY - 0.162 * S);
    ctx.quadraticCurveTo(gateX + 0.088 * S, gateY, gateX, gateY + 0.162 * S);
    ctx.quadraticCurveTo(gateX - 0.088 * S, gateY, gateX, gateY - 0.162 * S);
    ctx.closePath();
    const gateFill = ctx.createRadialGradient(gateX, gateY, S * 0.006, gateX, gateY, S * 0.145);
    gateFill.addColorStop(0.0, "rgba(14, 11, 26, 0.94)");
    gateFill.addColorStop(0.55, "rgba(5, 4, 12, 0.92)");
    gateFill.addColorStop(1.0, "rgba(2, 2, 5, 0.88)");
    ctx.fillStyle = gateFill;
    ctx.fill();
    ctx.strokeStyle = "rgba(196, 181, 253, 0.26)";
    ctx.lineWidth = Math.max(1.1, 1.25 * f.dpr);
    ctx.stroke();
    ctx.restore();

    // Seamless bottom & side dissolution into pure #000000 (eliminates any bottom cutoff seam!)
    const bottomMelt = ctx.createLinearGradient(bx, by + 0.52 * S, bx, by + 0.80 * S);
    bottomMelt.addColorStop(0.0, "rgba(0, 0, 0, 0.0)");
    bottomMelt.addColorStop(0.68, "rgba(0, 0, 0, 0.72)");
    bottomMelt.addColorStop(1.0, "rgba(0, 0, 0, 1.0)");
    ctx.fillStyle = bottomMelt;
    ctx.fillRect(bx - 0.45 * S, by + 0.50 * S, 0.90 * S, 0.56 * S);
    ctx.restore();

    // Fill Head with pure obsidian core + directional Orb under-chin chiaroscuro shading (NO vector outline!)
    ctx.save();
    drawHeadPath();
    ctx.fillStyle = "#030307";
    ctx.fill();
    ctx.clip();

    // Soft upward light wash cast from the 4D pentachoron onto the lower chin & cheekbones
    const chinLight = ctx.createRadialGradient(
      bx + (faceDx - bodyDx) * 0.5, by + 0.365 * S, S * 0.008,
      bx, by + 0.285 * S, S * 0.19
    );
    chinLight.addColorStop(0.0, "rgba(240, 246, 145, 0.38)");
    chinLight.addColorStop(0.30, "rgba(202, 188, 255, 0.22)");
    chinLight.addColorStop(0.66, "rgba(104, 86, 182, 0.08)");
    chinLight.addColorStop(1.0, "rgba(0, 0, 0, 0.0)");
    ctx.fillStyle = chinLight;
    ctx.fillRect(bx - 0.14 * S, by + 0.08 * S, 0.28 * S, 0.29 * S);

    // Subtle temple celestial rim light responsive to camera yaw
    const rimBias = Math.max(-1, Math.min(1, camYaw * 1.6));
    const headGrad = ctx.createLinearGradient(bx - 0.105 * S, by + 0.19 * S, bx + 0.105 * S, by + 0.19 * S);
    headGrad.addColorStop(0.0, `rgba(196, 181, 253, ${(0.24 + Math.max(0, -rimBias) * 0.18).toFixed(3)})`);
    headGrad.addColorStop(0.22, "rgba(8, 7, 15, 0.0)");
    headGrad.addColorStop(0.78, "rgba(8, 7, 15, 0.0)");
    headGrad.addColorStop(1.0, `rgba(196, 181, 253, ${(0.24 + Math.max(0, rimBias) * 0.18).toFixed(3)})`);
    ctx.fillStyle = headGrad;
    ctx.fillRect(bx - 0.12 * S, by + 0.08 * S, 0.24 * S, 0.28 * S);

    // Deep cosmic shadow across upper brow so the glowing eyes burn with eerie contrast
    const browShadow = ctx.createRadialGradient(bx, by + 0.175 * S, S * 0.01, bx, by + 0.18 * S, S * 0.11);
    browShadow.addColorStop(0.0, "rgba(2, 2, 5, 0.72)");
    browShadow.addColorStop(1.0, "rgba(2, 2, 5, 0.0)");
    ctx.fillStyle = browShadow;
    ctx.fillRect(bx - 0.12 * S, by + 0.08 * S, 0.24 * S, 0.18 * S);
    ctx.restore();
  }

  // -----------------------------------------------------------------------
  // 1D. Piercing, Serene Featureless Cosmic Eyes Looking Down at the 5-Cell
  //     Pure Truth divinity + Orb downward gaze (zero cartoon nose/mouth lines!)
  // -----------------------------------------------------------------------
  function drawEntityEyes2D(ctx, f, t) {
    const { S, baseCx, baseCy, faceDx, faceDy, yawS } = f;
    const fx = baseCx + faceDx;
    const fy = baseCy + faceDy;
    const eyeY = fy + 0.222 * S;
    const eyeSep = 0.039 * S;
    const eyeW = 0.026 * S;
    const eyeH = 0.0095 * S;
    const eyePulse = 0.90 + 0.10 * Math.sin(t * 2.1);

    for (const side of [-1, 1]) {
      const ex = fx + side * eyeSep;
      ctx.save();

      // Luminous chartreuse-white ethereal eye bloom
      const eGlow = ctx.createRadialGradient(ex, eyeY + eyeH * 0.2, 0, ex, eyeY + eyeH * 0.2, eyeW * 2.35);
      eGlow.addColorStop(0.0, `rgba(250, 255, 206, ${(0.56 * eyePulse).toFixed(3)})`);
      eGlow.addColorStop(0.32, `rgba(231, 246, 59, ${(0.22 * eyePulse).toFixed(3)})`);
      eGlow.addColorStop(0.72, "rgba(196, 181, 253, 0.06)");
      eGlow.addColorStop(1.0, "rgba(0, 0, 0, 0.0)");
      ctx.fillStyle = eGlow;
      ctx.beginPath();
      ctx.arc(ex, eyeY + eyeH * 0.2, eyeW * 2.35, 0, Math.PI * 2);
      ctx.fill();

      // Razor-sleek celestial almond eye (subtle inner tilt + lowered upper lid for calm downward gaze!)
      const innerX = ex - side * eyeW;
      const outerX = ex + side * eyeW;
      const innerY = eyeY + eyeH * 0.34;
      const outerY = eyeY - eyeH * 0.28;
      ctx.beginPath();
      ctx.moveTo(innerX, innerY);
      ctx.quadraticCurveTo(ex + side * eyeW * 0.12, eyeY - eyeH * 0.82, outerX, outerY);
      ctx.quadraticCurveTo(ex - side * eyeW * 0.06, eyeY + eyeH * 1.18, innerX, innerY);
      ctx.closePath();
      const eyeFill = ctx.createRadialGradient(ex, eyeY + eyeH * 0.22, 0, ex, eyeY, eyeW * 1.05);
      eyeFill.addColorStop(0.0, "#ffffff");
      eyeFill.addColorStop(0.52, "#f4ff9c");
      eyeFill.addColorStop(1.0, "rgba(218, 210, 255, 0.80)");
      ctx.fillStyle = eyeFill;
      ctx.fill();

      // Intense downward-focused white core glint locked onto the floating 4D pentachoron
      const gazeShiftX = -side * eyeW * 0.10 + yawS * eyeW * 0.16;
      const gazeShiftY = eyeH * 0.26;
      ctx.beginPath();
      ctx.arc(ex + gazeShiftX, eyeY + gazeShiftY, eyeH * 0.52, 0, Math.PI * 2);
      ctx.fillStyle = "rgba(255, 255, 255, 0.99)";
      ctx.fill();
      ctx.restore();
    }
  }

  // -----------------------------------------------------------------------
  // 1E. Ultra-Fine Sculptural Particle Rim & Shoulder Mist
  //     Replaces vector outlines with fine cosmic dust matching the 3D hand!
  // -----------------------------------------------------------------------
  // Offscreen cache for static 2D entity layers (halo, obsidian silhouette,
  // eyes, and 2,050 head/shoulder dust particles) so the fallback never re-runs
  // 2,500+ Canvas2D draw calls or radial gradients every frame.
  let bakedEntityW = 0;
  let bakedEntityH = 0;
  let bakedBodyCanvas = null;
  let bakedEyesCanvas = null;
  let bakedRimCanvas = null;

  function ensureBakedEntity2D(w, h) {
    if (bakedEntityW === w && bakedEntityH === h && bakedBodyCanvas && bakedEyesCanvas && bakedRimCanvas) {
      return;
    }
    bakedEntityW = w;
    bakedEntityH = h;
    if (!bakedBodyCanvas) bakedBodyCanvas = document.createElement("canvas");
    if (!bakedEyesCanvas) bakedEyesCanvas = document.createElement("canvas");
    if (!bakedRimCanvas) bakedRimCanvas = document.createElement("canvas");
    for (const c of [bakedBodyCanvas, bakedEyesCanvas, bakedRimCanvas]) {
      c.width = w;
      c.height = h;
    }
    const neutral = computeEntityFrame(w, h, 0, 0, 0, 0);

    const bCtx = bakedBodyCanvas.getContext("2d");
    bCtx.clearRect(0, 0, w, h);
    drawEntityHalo2D(bCtx, neutral);
    drawEntityBase2D(bCtx, neutral, 0);

    const eCtx = bakedEyesCanvas.getContext("2d");
    eCtx.clearRect(0, 0, w, h);
    drawEntityEyes2D(eCtx, neutral, 0);

    const rCtx = bakedRimCanvas.getContext("2d");
    rCtx.clearRect(0, 0, w, h);
    drawEntityStaticRim2D(rCtx, neutral);
  }

  function drawEntityStaticRim2D(ctx, f) {
    const { S, baseCx, baseCy, bodyDx, bodyDy } = f;
    const bx = baseCx + bodyDx;
    const by = baseCy + bodyDy;

    ctx.save();
    ctx.globalCompositeOperation = "lighter";
    for (let i = 0; i < ENTITY_RIM_PTS.length; i++) {
      const p = ENTITY_RIM_PTS[i];
      if (p.zone === 2) continue;
      let px, py, alpha, r, g, b, sz;
      if (p.zone === 0) {
        const ca = Math.cos(p.u), sa = Math.sin(p.u);
        const rx = (sa > 0 ? 0.095 * (1 - sa * 0.32) : 0.098) * S * p.v;
        const ry = 0.123 * S * p.v;
        px = bx + ca * rx + p.jitterX * S;
        py = by + 0.218 * S + sa * ry + p.jitterY * S;
        const chinProx = Math.max(0, sa);
        const rimSharp = Math.pow(Math.max(0, (p.v - 0.88) / 0.15), 1.4);
        alpha = 0.05 + rimSharp * 0.20 + chinProx * rimSharp * 0.22;
        r = Math.round(186 + chinProx * 48);
        g = Math.round(176 + chinProx * 68);
        b = Math.round(255 - chinProx * 115);
        sz = p.size * f.dpr;
      } else {
        const ax = Math.abs(p.u);
        const topY = 0.332 + Math.pow(ax, 1.38) * 0.175;
        const yNorm = topY + p.v * (0.34 - ax * 0.06);
        px = bx + p.u * (0.345 + p.v * 0.035) * S + p.jitterX * S;
        py = by + yNorm * S + p.jitterY * S;
        const edgeBoost = Math.exp(-p.v * 6.5);
        const fadeOut = Math.max(0, 1.0 - Math.max(0, (yNorm - 0.52) / 0.22));
        const warmMix = Math.min(1, p.v * 1.15 + ax * 0.35);
        alpha = (0.025 + edgeBoost * 0.24 + (1 - edgeBoost) * 0.065 * warmMix) * fadeOut;
        if (alpha < 0.015) continue;
        r = Math.round(186 + warmMix * 46);
        g = Math.round(176 + warmMix * 70);
        b = Math.round(255 - warmMix * 192);
        sz = p.size * f.dpr * (0.75 + warmMix * 0.55);
      }
      ctx.fillStyle = `rgba(${r}, ${g}, ${b}, ${alpha.toFixed(3)})`;
      ctx.beginPath();
      ctx.arc(px, py, sz, 0, Math.PI * 2);
      ctx.fill();
    }
    ctx.restore();
  }

  function drawEntityTendrilSparks2D(ctx, f, t) {
    const { S, baseCx, baseCy, tendrilDx, tendrilDy } = f;
    ctx.save();
    ctx.globalCompositeOperation = "lighter";
    // Batch all tendril embers into two fixed fills (zero per-particle string allocs).
    for (let pass = 0; pass < 2; pass++) {
      ctx.fillStyle = pass === 0 ? "rgba(198, 186, 255, 0.24)" : "rgba(231, 246, 59, 0.26)";
      ctx.beginPath();
      for (let i = 0; i < ENTITY_RIM_PTS.length; i += 2) {
        const p = ENTITY_RIM_PTS[i];
        if (p.zone !== 2) continue;
        const isGold = p.warm > 0.65 ? 1 : 0;
        if (isGold !== pass) continue;
        const tr = TENDRILS[p.u];
        const ox = baseCx + tendrilDx + tr.ox * S;
        const oy = baseCy + tendrilDy + tr.oy * S;
        const sp = evalTendrilSpine(tr, Math.min(1.08, p.v), ox, oy, tr.len * S, t, S);
        const cx = sp[0] + p.jitterX * S;
        const cy = sp[1] + p.jitterY * S;
        const sz = p.size * f.dpr;
        ctx.moveTo(cx + sz, cy);
        ctx.arc(cx, cy, sz, 0, Math.PI * 2);
      }
      ctx.fill();
    }
    ctx.restore();
  }

  function drawChestEyePupil2D(ctx, f, t) {
    const { S, baseCx, baseCy, bodyDx, bodyDy, chestPupilDx, chestPupilDy } = f;
    const gx = baseCx + bodyDx;
    const gy = baseCy + bodyDy + 0.525 * S;
    const px = gx + chestPupilDx;
    const py = gy + chestPupilDy;
    const pulse = 0.88 + 0.12 * Math.sin(t * 1.8);

    ctx.save();
    // Clip cleanly inside the recessed vertical almond chest socket
    ctx.beginPath();
    ctx.moveTo(gx, gy - 0.160 * S);
    ctx.quadraticCurveTo(gx + 0.086 * S, gy, gx, gy + 0.160 * S);
    ctx.quadraticCurveTo(gx - 0.086 * S, gy, gx, gy - 0.160 * S);
    ctx.closePath();
    ctx.clip();

    // Soft hypnotic iris aura following the 4D pentachoron
    const irisGlow = ctx.createRadialGradient(px, py, 0, px, py, 0.072 * S);
    irisGlow.addColorStop(0.0, `rgba(231, 246, 59, ${(0.44 * pulse).toFixed(3)})`);
    irisGlow.addColorStop(0.32, `rgba(196, 181, 253, ${(0.28 * pulse).toFixed(3)})`);
    irisGlow.addColorStop(0.75, "rgba(116, 94, 210, 0.08)");
    irisGlow.addColorStop(1.0, "rgba(0, 0, 0, 0.0)");
    ctx.fillStyle = irisGlow;
    ctx.beginPath();
    ctx.arc(px, py, 0.072 * S, 0, Math.PI * 2);
    ctx.fill();

    // Concentric Truth-Gate iris rings locked to the tracking gaze
    for (let ri = 1; ri <= 4; ri++) {
      ctx.beginPath();
      ctx.arc(px, py, ri * 0.0155 * S, 0, Math.PI * 2);
      ctx.strokeStyle = ri === 1
        ? `rgba(238, 250, 108, ${(0.58 * pulse).toFixed(3)})`
        : `rgba(196, 181, 253, ${((0.32 - ri * 0.05) * pulse).toFixed(3)})`;
      ctx.lineWidth = Math.max(0.95, 1.15 * f.dpr);
      ctx.stroke();
    }

    // Crisp dark dilated pupil core + tiny bright pentachoron reflection glint
    ctx.beginPath();
    ctx.ellipse(px, py, 0.0068 * S, 0.0145 * S, 0, 0, Math.PI * 2);
    ctx.fillStyle = "rgba(4, 3, 10, 0.94)";
    ctx.fill();
    ctx.beginPath();
    ctx.arc(px + 0.0022 * S, py - 0.0038 * S, 0.0026 * S, 0, Math.PI * 2);
    ctx.fillStyle = `rgba(248, 255, 188, ${(0.90 * pulse).toFixed(3)})`;
    ctx.fill();
    ctx.restore();
  }

  function renderCosmicEntity(t, camYaw, camPitch, scroll) {
    const ctx = ensureEntity2D();
    if (!ctx || !entityCanvas) return;
    const w = entityCanvas.width;
    const h = entityCanvas.height;
    if (!w || !h) return;

    ensureBakedEntity2D(w, h);
    ctx.clearRect(0, 0, w, h);
    const f = computeEntityFrame(w, h, camYaw, camPitch, scroll, t);
    drawEntityTendrils2D(ctx, f, t);
    ctx.drawImage(bakedBodyCanvas, f.bodyDx, f.bodyDy);
    drawChestEyePupil2D(ctx, f, t);
    // Project front-surface eyes & chest Gate with subtle cylindrical foreshortening
    const fxPivot = f.baseCx + f.faceDx;
    const cosFace = Math.cos(camYaw * 0.68);
    ctx.save();
    ctx.translate(fxPivot, 0);
    ctx.scale(cosFace, 1);
    ctx.translate(-f.baseCx, 0);
    ctx.drawImage(bakedEyesCanvas, 0, f.faceDy);
    ctx.restore();
    ctx.save();
    ctx.globalCompositeOperation = "lighter";
    ctx.globalAlpha = 0.80 + 0.20 * Math.sin(t * 0.95);
    ctx.drawImage(bakedRimCanvas, f.bodyDx, f.bodyDy);
    ctx.restore();
    drawEntityTendrilSparks2D(ctx, f, t);
  }

  // Decode clean sculpted 3D cupped right hand point cloud (hand-cloud.bin)
  async function loadHandCloud(auraCount) {
    const resp = await fetch("./hand-cloud.bin");
    if (!resp.ok) throw new Error(`hand-cloud.bin HTTP ${resp.status}`);
    const buf = await resp.arrayBuffer();
    const dv = new DataView(buf);
    const surfCount = dv.getUint32(0, true);
    const minX = dv.getFloat32(4, true), minY = dv.getFloat32(8, true), minZ = dv.getFloat32(12, true);
    const maxX = dv.getFloat32(16, true), maxY = dv.getFloat32(20, true), maxZ = dv.getFloat32(24, true);
    const rx = maxX - minX, ry = maxY - minY, rz = maxZ - minZ;

    const qpos = new Uint16Array(buf, 28, surfCount * 3);
    const qnrm = new Int8Array(buf, 28 + surfCount * 6, surfCount * 3);

    // Broad, loose, organically sweeping 3D right arm proportioned to the entity's
    // colossal shoulders, curving from his right flank smoothly into the wrist cuff
    // so it stays attached to his right shoulder across all yaw AND pitch angles.
    const HAND_YAW = (20.0 * Math.PI) / 180.0;
    const ch = Math.cos(HAND_YAW), sh = Math.sin(HAND_YAW);
    const wristLocal = [0.036, -0.957, -0.07];
    const handShift = [-0.06, 0.01, 0.02];
    const wristPos = [
      wristLocal[0] + handShift[0],
      wristLocal[1] + handShift[1],
      wristLocal[2] + handShift[2],
    ];

    const armCount = 7400;
    const totalSurf = surfCount + armCount;
    const total = totalSurf + auraCount;
    const pos = new Float32Array(total * 3);
    const norm = new Float32Array(total * 3);
    // aMeta: x=layer (0=hand surface, <0=-armFade for 3D right arm, 1=soft aura), y=phase, z=sizeJitter
    const meta = new Float32Array(total * 3);

    for (let i = 0; i < surfCount; i++) {
      const i3 = i * 3;
      const lx = minX + (qpos[i3] / 65535) * rx;
      const ly = minY + (qpos[i3 + 1] / 65535) * ry;
      const lz = minZ + (qpos[i3 + 2] / 65535) * rz;

      const lnx = qnrm[i3] / 127;
      const lny = qnrm[i3 + 1] / 127;
      const lnz = qnrm[i3 + 2] / 127;

      // Natural right-hand rest angle (+20 deg) aligned with the sweeping forearm
      const dx = lx - wristLocal[0], dy = ly - wristLocal[1], dz = lz - wristLocal[2];
      const px = dx * ch + dz * sh + wristPos[0];
      const py = dy + wristPos[1];
      const pz = -dx * sh + dz * ch + wristPos[2];

      const nx = lnx * ch + lnz * sh;
      const ny = lny;
      const nz = -lnx * sh + lnz * ch;

      const micro = (rand() - 0.5) * 0.005;
      pos[i3] = px + nx * micro;
      pos[i3 + 1] = py + ny * micro;
      pos[i3 + 2] = pz + nz * micro;

      norm[i3] = nx;
      norm[i3 + 1] = ny;
      norm[i3 + 2] = nz;

      meta[i3] = 0.0;
      meta[i3 + 1] = rand() * Math.PI * 2;
      meta[i3 + 2] = 0.62 + rand() * 0.88;
    }

    const sstep = (e0, e1, x) => {
      const t = Math.max(0, Math.min(1, (x - e0) / (e1 - e0)));
      return t * t * (3 - 2 * t);
    };

    // Cubic Bezier along his actual broad right flank:
    // shoulder (-1.42,-0.22,-0.92) -> loose outer elbow (-1.42,-0.98,-0.72)
    // -> broad sweeping forearm (-0.64,-1.10,-0.36) -> wrist cuff.
    // Because the elbow stays on his broad right flank (x=-1.42, z=-0.72), the arm
    // ALWAYS leads cleanly back-left to his right shoulder even under down-left drag!
    const P0 = [-1.42, -0.22, -0.92];
    const P1 = [-1.42, -0.98, -0.72];
    const P2 = [-0.64, -1.10, -0.36];
    const P3 = [wristPos[0], wristPos[1], wristPos[2] + 0.02];

    for (let i = 0; i < armCount; i++) {
      const u = Math.pow(rand(), 0.90);
      const theta = rand() * Math.PI * 2;
      const t1 = 1 - u;
      const b0 = t1 * t1 * t1;
      const b1 = 3 * t1 * t1 * u;
      const b2 = 3 * t1 * u * u;
      const b3 = u * u * u;
      const cx = b0 * P0[0] + b1 * P1[0] + b2 * P2[0] + b3 * P3[0];
      const cy = b0 * P0[1] + b1 * P1[1] + b2 * P2[1] + b3 * P3[1];
      const cz = b0 * P0[2] + b1 * P1[2] + b2 * P2[2] + b3 * P3[2];

      let tx = 3 * t1 * t1 * (P1[0] - P0[0]) + 6 * t1 * u * (P2[0] - P1[0]) + 3 * u * u * (P3[0] - P2[0]);
      let ty = 3 * t1 * t1 * (P1[1] - P0[1]) + 6 * t1 * u * (P2[1] - P1[1]) + 3 * u * u * (P3[1] - P2[1]);
      let tz = 3 * t1 * t1 * (P1[2] - P0[2]) + 6 * t1 * u * (P2[2] - P1[2]) + 3 * u * u * (P3[2] - P2[2]);
      const tLen = Math.hypot(tx, ty, tz) || 1;
      tx /= tLen; ty /= tLen; tz /= tLen;

      // Smooth orthonormal frame along curve (safe near vertical upper arm)
      let sx, sy, sz;
      if (Math.abs(ty) < 0.90) {
        sx = -tz; sy = 0; sz = tx;
      } else {
        sx = 0; sy = tz; sz = -ty;
      }
      const sLen = Math.hypot(sx, sy, sz) || 1;
      sx /= sLen; sy /= sLen; sz /= sLen;
      const ux = sy * tz - sz * ty;
      const uy = sz * tx - sx * tz;
      const uz = sx * ty - sy * tx;

      // Colossal proportionate taper: broad shoulder/sleeve (0.42) -> elbow (0.34)
      // -> muscular forearm (0.25) -> exact wrist cuff (0.172 x 0.135)
      const radX = 0.42 * Math.pow(1 - u, 1.15) + 0.172 * (1 - Math.pow(1 - u, 1.15)) + 0.035 * Math.sin(u * Math.PI);
      const radY = 0.40 * Math.pow(1 - u, 1.15) + 0.135 * (1 - Math.pow(1 - u, 1.15)) + 0.028 * Math.sin(u * Math.PI);
      const ct = Math.cos(theta), st = Math.sin(theta);

      let nx = ct * sx + st * ux;
      let ny = ct * sy + st * uy;
      let nz = ct * sz + st * uz;
      const nLen = Math.hypot(nx, ny, nz) || 1;
      nx /= nLen; ny /= nLen; nz /= nLen;

      const micro = (rand() - 0.5) * 0.011;
      const o3 = (surfCount + i) * 3;
      pos[o3] = cx + ct * radX * sx + st * radY * ux + nx * micro;
      pos[o3 + 1] = cy + ct * radX * sy + st * radY * uy + ny * micro;
      pos[o3 + 2] = cz + ct * radX * sz + st * radY * uz + nz * micro;

      norm[o3] = nx;
      norm[o3 + 1] = ny;
      norm[o3 + 2] = nz;

      // Soft atmospheric dissolution from obsidian shoulder -> luminous forearm -> wrist cross-fade
      const shFade = Math.pow(sstep(0.05, 0.52, u), 1.25);
      const wrFade = 1.0 - 0.54 * sstep(0.87, 1.0, u);
      const armFade = Math.max(0.004, shFade * wrFade);
      meta[o3] = -armFade;
      meta[o3 + 1] = rand() * Math.PI * 2;
      meta[o3 + 2] = 0.60 + rand() * 0.85;
    }

    // Soft chartreuse-lavender bokeh halo drifting gently around the cupped palm, wrist & forearm
    let out = totalSurf;
    for (let i = 0; i < auraCount; i++) {
      const fromArm = rand() < 0.20;
      const srcIdx = fromArm
        ? surfCount + Math.floor(rand() * armCount)
        : Math.floor(rand() * surfCount);
      const src = srcIdx * 3;
      const sx = pos[src], sy = pos[src + 1], sz = pos[src + 2];
      const nx = norm[src], ny = norm[src + 1], nz = norm[src + 2];
      const wristBoost = Math.max(0, Math.min(1, (0.28 - sz) / 0.50));
      const spread = 0.018 + wristBoost * 0.085;
      const o3 = out * 3;
      pos[o3] = sx + nx * spread * rand() + (rand() - 0.5) * spread * 1.3;
      pos[o3 + 1] = sy + ny * spread * rand() + (rand() - 0.5) * spread * 1.05;
      pos[o3 + 2] = sz + nz * spread * rand() + (rand() - 0.5) * spread;
      norm[o3] = nx;
      norm[o3 + 1] = ny;
      norm[o3 + 2] = nz;
      meta[o3] = 1.0;
      meta[o3 + 1] = rand() * Math.PI * 2;
      meta[o3 + 2] = 1.5 + wristBoost * 2.0 + rand() * 1.2;
      out++;
    }

    return { pos, norm, meta, count: total, surfCount: totalSurf };
  }

  // ---- 4D Pentachoron (Regular 5-Cell in R^4) Particle & Filament Geometry ----
  const invSqrt5 = 1 / Math.sqrt(5);
  const PENTA_VERTS_4D = [
    [1, 1, 1, -invSqrt5],
    [1, -1, -1, -invSqrt5],
    [-1, 1, -1, -invSqrt5],
    [-1, -1, 1, -invSqrt5],
    [0, 0, 0, Math.sqrt(5) - invSqrt5],
  ].map(([x, y, z, w]) => {
    const len = Math.hypot(x, y, z, w);
    return [x / len, y / len, z / len, w / len];
  });

  const PENTA_EDGES = [];
  for (let i = 0; i < 5; i++) {
    for (let j = i + 1; j < 5; j++) PENTA_EDGES.push([i, j]);
  }
  const PENTA_FACES = [];
  for (let i = 0; i < 5; i++) {
    for (let j = i + 1; j < 5; j++) {
      for (let k = j + 1; k < 5; k++) PENTA_FACES.push([i, j, k]);
    }
  }

  const PENTA_SAMPLES = [];
  // 10 edges x 200 shimmering filament particles
  for (let e = 0; e < PENTA_EDGES.length; e++) {
    const [a, b] = PENTA_EDGES[e];
    for (let k = 0; k < 200; k++) {
      const t = (k + rand()) / 200;
      PENTA_SAMPLES.push({
        kind: 0, a, b, c: 0, u: 1 - t, v: t, w: 0,
        jitter: [(rand() - 0.5) * 0.014, (rand() - 0.5) * 0.014, (rand() - 0.5) * 0.014],
        size: 1.05 + rand() * 0.85,
        phase: rand() * Math.PI * 2,
      });
    }
  }
  // 10 triangular 2-faces x 220 luminous volumetric face dust particles
  for (let f = 0; f < PENTA_FACES.length; f++) {
    const [a, b, c] = PENTA_FACES[f];
    for (let k = 0; k < 220; k++) {
      let r1 = rand(), r2 = rand();
      if (r1 + r2 > 1) { r1 = 1 - r1; r2 = 1 - r2; }
      PENTA_SAMPLES.push({
        kind: 1, a, b, c, u: 1 - r1 - r2, v: r1, w: r2,
        jitter: [(rand() - 0.5) * 0.013, (rand() - 0.5) * 0.013, (rand() - 0.5) * 0.013],
        size: 0.85 + rand() * 0.72,
        phase: rand() * Math.PI * 2,
      });
    }
  }
  // 5 vertices x 85 radiant core flare cluster particles
  for (let vIdx = 0; vIdx < 5; vIdx++) {
    for (let k = 0; k < 85; k++) {
      const rr = Math.pow(rand(), 1.8) * 0.08;
      const u = rand() * 2 - 1;
      const phi = rand() * Math.PI * 2;
      const sr = Math.sqrt(Math.max(0, 1 - u * u));
      PENTA_SAMPLES.push({
        kind: 2, a: vIdx, b: vIdx, c: vIdx, u: 1, v: 0, w: 0,
        jitter: [sr * Math.cos(phi) * rr, u * rr, sr * Math.sin(phi) * rr],
        size: 1.45 + rand() * 1.55,
        phase: rand() * Math.PI * 2,
      });
    }
  }

  // Swirling orbital energy ribbons wrapping around the giant floating 4D Pentachoron
  const RIBBON_COUNT = 2100;
  const RIBBONS = [];
  for (let i = 0; i < RIBBON_COUNT; i++) {
    const band = i % 3;
    RIBBONS.push({
      band,
      theta: rand() * Math.PI * 2,
      speed: (band === 0 ? 0.58 : band === 1 ? -0.44 : 0.34) * (0.9 + rand() * 0.2),
      radius: (band === 0 ? 0.49 : band === 1 ? 0.43 : 0.55) + (rand() - 0.5) * 0.026,
      spreadY: (rand() - 0.5) * 0.024,
      size: 1.0 + rand() * 1.35,
      phase: rand() * Math.PI * 2,
    });
  }

  // Rising levitation motes from the sculpted palm cup up to the 5-cell
  const MOTE_COUNT = 420;
  const MOTES = [];
  for (let i = 0; i < MOTE_COUNT; i++) {
    MOTES.push({
      angle: rand() * Math.PI * 2,
      radius: 0.05 + Math.pow(rand(), 0.72) * 0.48,
      speed: 0.14 + rand() * 0.24,
      offset: rand(),
      size: 0.75 + rand() * 1.15,
    });
  }

  function computePentachoron3D(t, dragX, dragY, scrollNorm) {
    const aXW = t * 0.42 + 0.92 + dragX + scrollNorm * 1.4;
    const aYW = t * 0.28 + 0.68 + dragY;
    const aXZ = t * 0.35 + 0.52;
    const aZW = t * 0.18 + 0.36;

    const cXW = Math.cos(aXW), sXW = Math.sin(aXW);
    const cYW = Math.cos(aYW), sYW = Math.sin(aYW);
    const cXZ = Math.cos(aXZ), sXZ = Math.sin(aXZ);
    const cZW = Math.cos(aZW), sZW = Math.sin(aZW);
    const cT = Math.cos(0.42), sT = Math.sin(0.42);

    const cx = -0.02;
    const cy = -0.17 + Math.sin(t * 1.25) * 0.020 + scrollNorm * 0.14;
    const cz = 0.50;
    const scale = 0.44;

    const verts3D = new Array(5);
    for (let i = 0; i < 5; i++) {
      const [vx, vy, vz, vw] = PENTA_VERTS_4D[i];
      const x1 = vx * cXW - vw * sXW;
      const w1 = vx * sXW + vw * cXW;
      const y1 = vy * cYW - w1 * sYW;
      const w2 = vy * sYW + w1 * cYW;
      const x2 = x1 * cXZ - vz * sXZ;
      const z1 = x1 * sXZ + vz * cXZ;
      const z2 = z1 * cZW - w2 * sZW;
      const w3 = z1 * sZW + w2 * cZW;

      const p4 = 2.15 / (2.15 - w3);
      const x3 = x2 * p4;
      const y3 = y1 * p4 * cT - z2 * p4 * sT;
      const z3 = y1 * p4 * sT + z2 * p4 * cT;
      verts3D[i] = [cx + x3 * scale, cy + y3 * scale, cz + z3 * scale, w3];
    }
    return { verts3D, center: [cx, cy, cz] };
  }

  // ---- Shared Animation & Interaction State ----
  let running = !reducedMotion.matches;
  let elapsed = 0.48;
  let lastTs = 0;
  let rafId = 0;
  let onScreen = true;
  let pageVisible = !document.hidden;
  let dpr = Math.min(window.devicePixelRatio || 1, 1.5);
  let lastWordmarkTransform = "";

  let ptrNdcX = 9.0, ptrNdcY = 9.0;
  let smoothPtrX = 9.0, smoothPtrY = 9.0;
  let ptrActive = 0.0;
  let targetPtrActive = 0.0;
  // Interactive 3D camera orbit (click-and-drag with inertia) + gentle pointer parallax
  let orbitYaw = 0.0, orbitPitch = 0.0;
  let targetOrbitYaw = 0.0, targetOrbitPitch = 0.0;
  let velYaw = 0.0, velPitch = 0.0;
  let hoverTiltX = 0.0, hoverTiltY = 0.0;
  let targetHoverX = 0.0, targetHoverY = 0.0;
  let dragX = 0, dragY = 0;
  let dragging = false;
  let lastClientX = 0, lastClientY = 0;
  let scrollNorm = 0;

  // Constrained diorama vantage cone so all 4 depth layers stay seamlessly coupled
  const YAW_MIN = -0.56;
  const YAW_MAX = 0.56;
  const PITCH_MIN = -0.28;
  const PITCH_MAX = 0.34;
  const clampYaw = (v) => Math.max(YAW_MIN, Math.min(YAW_MAX, v));
  const clampPitch = (v) => Math.max(PITCH_MIN, Math.min(PITCH_MAX, v));

  const shouldAnimate = () => running && onScreen && pageVisible;

  function syncToggleLabel() {
    if (toggleBtn) toggleBtn.textContent = running ? "Pause" : "Play";
  }
  syncToggleLabel();

  let lastFrameDt = 1 / 60;

  function updateViewState() {
    const dt = lastFrameDt;
    const ptrEase = 1 - Math.exp(-10 * dt);
    const hoverEase = 1 - Math.exp(-5.5 * dt);
    smoothPtrX += (ptrNdcX - smoothPtrX) * ptrEase;
    smoothPtrY += (ptrNdcY - smoothPtrY) * ptrEase;
    ptrActive += (targetPtrActive - ptrActive) * (1 - Math.exp(-7 * dt));
    hoverTiltX += (targetHoverX - hoverTiltX) * hoverEase;
    hoverTiltY += (targetHoverY - hoverTiltY) * hoverEase;

    if (dragging) {
      const dragEase = 1 - Math.exp(-16 * dt);
      orbitYaw += (targetOrbitYaw - orbitYaw) * dragEase;
      orbitPitch += (targetOrbitPitch - orbitPitch) * dragEase;
    } else {
      // Smooth liquid harmonic spring back to equilibrium on release.
      const k = 22.0;
      const damp = 7.4;
      velYaw += (-k * orbitYaw - damp * velYaw) * dt;
      velPitch += (-k * orbitPitch - damp * velPitch) * dt;
      orbitYaw += velYaw * dt;
      orbitPitch += velPitch * dt;
      if (Math.abs(orbitYaw) < 0.0003 && Math.abs(velYaw) < 0.0003) {
        orbitYaw = 0;
        velYaw = 0;
      }
      if (Math.abs(orbitPitch) < 0.0003 && Math.abs(velPitch) < 0.0003) {
        orbitPitch = 0;
        velPitch = 0;
      }
      const dragDecay = Math.exp(-4.5 * dt);
      dragX *= dragDecay;
      dragY *= dragDecay;
      if (Math.abs(dragX) < 0.0004) dragX = 0;
      if (Math.abs(dragY) < 0.0004) dragY = 0;
    }
    return {
      camYaw: clampYaw(orbitYaw + hoverTiltX),
      camPitch: clampPitch(orbitPitch + hoverTiltY),
    };
  }

  function updateWordmark(t, camYaw, camPitch, w, h) {
    if (!wordmarkEl) return;
    const cssW = w / dpr;
    const cssH = h / dpr;
    const yawTotal = camYaw + Math.sin(t * 0.30) * 0.022;
    const pitchTotal = camPitch + scrollNorm * 0.08;
    const wx = -Math.sin(yawTotal) * cssW * 0.032;
    const wy = -Math.sin(pitchTotal) * cssH * 0.030 - scrollNorm * cssH * 0.09;
    const rotY = (yawTotal * 180 / Math.PI) * 0.58;
    const rotX = -(pitchTotal * 180 / Math.PI) * 0.55;
    const nextTransform =
      `perspective(1100px) translate3d(${wx.toFixed(1)}px, ${wy.toFixed(1)}px, 0) rotateY(${rotY.toFixed(2)}deg) rotateX(${rotX.toFixed(2)}deg)`;
    if (nextTransform !== lastWordmarkTransform) {
      lastWordmarkTransform = nextTransform;
      wordmarkEl.style.transform = nextTransform;
    }
  }

  function updateScrollNorm() {
    const h = Math.max(1, window.innerHeight);
    scrollNorm = Math.max(0, Math.min(1.2, window.scrollY / h));
  }
  updateScrollNorm();
  window.addEventListener("scroll", updateScrollNorm, { passive: true });

  canvas.addEventListener("pointermove", (e) => {
    const rect = canvas.getBoundingClientRect();
    const nx = ((e.clientX - rect.left) / Math.max(1, rect.width)) * 2 - 1;
    const ny = -(((e.clientY - rect.top) / Math.max(1, rect.height)) * 2 - 1);
    ptrNdcX = nx;
    ptrNdcY = ny;
    targetPtrActive = dragging ? 0.0 : 1.0;
    targetHoverX = nx * 0.12;
    targetHoverY = -ny * 0.08;

    if (dragging) {
      const dx = e.clientX - lastClientX;
      const dy = e.clientY - lastClientY;
      lastClientX = e.clientX;
      lastClientY = e.clientY;
      const dYaw = dx * 0.0058;
      const dPitch = dy * 0.0052;
      targetOrbitYaw = clampYaw(targetOrbitYaw + dYaw);
      targetOrbitPitch = clampPitch(targetOrbitPitch + dPitch);
      velYaw = dYaw * 0.72;
      velPitch = dPitch * 0.72;
      // Also subtly turn the 4D pentachoron as you orbit around it
      dragX += dx * 0.0025;
      dragY += dy * 0.0020;
      if (!running) {
        orbitYaw = targetOrbitYaw;
        orbitPitch = targetOrbitPitch;
        renderScene(elapsed);
      }
    }
  });

  canvas.addEventListener("pointerleave", () => {
    targetPtrActive = 0.0;
    targetHoverX = 0.0;
    targetHoverY = 0.0;
  });

  canvas.addEventListener("pointerdown", (e) => {
    dragging = true;
    velYaw = 0;
    velPitch = 0;
    targetPtrActive = 0.0;
    lastClientX = e.clientX;
    lastClientY = e.clientY;
    canvas.setPointerCapture(e.pointerId);
  });

  const endDrag = () => {
    dragging = false;
    targetOrbitYaw = 0.0;
    targetOrbitPitch = 0.0;
    velYaw = 0.0;
    velPitch = 0.0;
  };
  canvas.addEventListener("pointerup", endDrag);
  canvas.addEventListener("pointercancel", endDrag);

  canvas.addEventListener("dblclick", () => {
    targetOrbitYaw = 0.0;
    targetOrbitPitch = 0.0;
    velYaw = 0.0;
    velPitch = 0.0;
    if (!running) {
      orbitYaw = 0.0;
      orbitPitch = 0.0;
      renderScene(elapsed);
    }
  });

  function syncCanvasSize() {
    dpr = Math.min(window.devicePixelRatio || 1, 1.5);
    const rect = canvas.getBoundingClientRect();
    const w = Math.max(1, Math.round(rect.width * dpr));
    const h = Math.max(1, Math.round(rect.height * dpr));
    if (canvas.width !== w || canvas.height !== h) {
      canvas.width = w;
      canvas.height = h;
    }
    // Entity backdrop is soft atmospheric silhouettes + glowing mist, so 1x CSS
    // resolution looks identical while cutting fillrate 2.25x-4x on HiDPI.
    const ew = Math.max(1, Math.round(rect.width));
    const eh = Math.max(1, Math.round(rect.height));
    if (entityCanvas && (entityCanvas.width !== ew || entityCanvas.height !== eh)) {
      entityCanvas.width = ew;
      entityCanvas.height = eh;
    }
  }

  // ---- Renderer initialization: WebGPU first, WebGL/2D fallback ----
  let renderScene = () => {};
  let handCount = 0;
  let handSurfCount = 0;
  let gpuScene = null;
  let fallbackStarted = false;

  function startFallback() {
    if (fallbackStarted) return;
    fallbackStarted = true;
    const gl = canvas.getContext("webgl", {
      alpha: true,
      antialias: true,
      depth: true,
      powerPreference: "high-performance",
    });

    if (gl) {
    function compileShader(type, src) {
      const sh = gl.createShader(type);
      gl.shaderSource(sh, src);
      gl.compileShader(sh);
      if (!gl.getShaderParameter(sh, gl.COMPILE_STATUS)) {
        console.error(gl.getShaderInfoLog(sh));
        gl.deleteShader(sh);
        return null;
      }
      return sh;
    }

    function createProgram(vsSrc, fsSrc) {
      const vs = compileShader(gl.VERTEX_SHADER, vsSrc);
      const fs = compileShader(gl.FRAGMENT_SHADER, fsSrc);
      if (!vs || !fs) return null;
      const prog = gl.createProgram();
      gl.attachShader(prog, vs);
      gl.attachShader(prog, fs);
      gl.linkProgram(prog);
      if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) {
        console.error(gl.getProgramInfoLog(prog));
        return null;
      }
      return prog;
    }

    // ---- Shader 1: Foreground Sculpted 3D Cupped Particle Hand ----
    const handVS = `
      precision highp float;
      attribute vec3 aPos;
      attribute vec3 aNorm;
      attribute vec3 aMeta; // x=layer(0 hand surface, 1 soft aura), y=phase, z=size

      uniform float uTime;
      uniform float uAspect;
      uniform float uDpr;
      uniform vec2 uTilt;
      uniform vec2 uPtr;
      uniform float uPtrActive;
      uniform float uScroll;
      uniform vec3 uPentaPos;

      varying vec3 vColor;
      varying float vAlpha;
      varying float vSoft;

      void main() {
        float isAura = step(0.5, aMeta.x);
        float isArm = step(aMeta.x, -0.0005);
        float armFade = clamp(-aMeta.x, 0.0, 1.0);
        vec3 p = aPos;
        vec3 n = aNorm;

        // Subtle living shimmer locked to entity chest breath
        float breathe = sin(uTime * 0.72 + aMeta.y) * 0.0030;
        p += n * breathe;
        p.y += sin(uTime * 0.65) * 0.012 - uScroll * 0.18;

        // True symmetric 3D torso-centered orbital pivot shared across right arm,
        // cupped hand, pentachoron, and entity backdrop so both left & right orbits
        // obey real perspective and foreshortening.
        float yaw = uTilt.x + sin(uTime * 0.30) * 0.022;
        float pitch = uTilt.y + uScroll * 0.08;
        vec3 pivot = vec3(0.0, -0.22, -0.68);
        vec3 rel = p - pivot;
        float cy = cos(yaw), sy = sin(yaw);
        float cp = cos(pitch), sp = sin(pitch);

        vec3 pr = vec3(rel.x * cy + rel.z * sy, rel.y, -rel.x * sy + rel.z * cy);
        vec3 p2 = vec3(pr.x, pr.y * cp - pr.z * sp, pr.y * sp + pr.z * cp) + pivot;

        vec3 nr = vec3(n.x * cy + n.z * sy, n.y, -n.x * sy + n.z * cy);
        vec3 n2 = normalize(vec3(nr.x, nr.y * cp - nr.z * sp, nr.y * sp + nr.z * cp));

        // Perspective projection with portrait-safe framing
        float camDist = 2.94;
        float zView = camDist - p2.z;
        float portraitZoom = clamp(uAspect * 1.12, 0.52, 1.0);
        float fovScale = 1.48 * portraitZoom;
        vec2 ndc = vec2(p2.x / (zView * uAspect), p2.y / zView) * fovScale;
        ndc.y += mix(0.20, 0.04, smoothstep(0.55, 1.0, uAspect));

        // Interactive cursor particle parting
        vec2 toPtr = ndc - uPtr;
        vec2 toPtrScaled = vec2(toPtr.x * uAspect, toPtr.y);
        float ptrDist = length(toPtrScaled);
        float repel = smoothstep(0.20, 0.0, ptrDist) * uPtrActive;
        if (ptrDist > 0.0005 && repel > 0.0) {
          vec2 dir = toPtrScaled / ptrDist;
          ndc += vec2(dir.x / uAspect, dir.y) * (repel * repel * 0.15);
        }

        // Real-time upward/downward illumination from the giant floating 4D Pentachoron
        vec3 toPenta = uPentaPos - aPos;
        float pentaDist = length(toPenta);
        float pentaLit = clamp(dot(aNorm, normalize(toPenta)), 0.0, 1.0)
                       * exp(-pentaDist * mix(0.72, 0.44, isArm));
        float fresnel = pow(1.0 - clamp(abs(n2.z), 0.0, 1.0), 1.50);
        float frontFill = clamp(dot(n2, normalize(vec3(0.0, 0.25, 0.97))), 0.0, 1.0);
        float frontFace = smoothstep(-0.35, 0.25, n2.z);

        vec3 iceWhite = vec3(0.99, 0.98, 1.00);
        vec3 lavender = vec3(0.76, 0.68, 1.00);
        vec3 shadowViolet = vec3(0.30, 0.24, 0.56);
        vec3 acidGold = vec3(0.92, 0.97, 0.30);

        float wristFade = smoothstep(-0.20, 0.04, aPos.z);
        float surfFade = mix(wristFade, armFade * 0.90, isArm);
        float auraFade = smoothstep(-1.18, 0.08, aPos.z);

        vec3 baseCol = mix(shadowViolet, lavender, clamp(frontFill * 0.48 + pentaLit * 0.85, 0.0, 1.0));
        baseCol = mix(baseCol, iceWhite, clamp(pentaLit * 0.88 + fresnel * 0.44, 0.0, 1.0));
        baseCol = mix(baseCol, mix(iceWhite, acidGold, 0.44), pentaLit * pentaLit * 0.66);
        baseCol = mix(baseCol, mix(shadowViolet, lavender, 0.80), isArm * 0.26);

        float handAlpha = (0.068 + frontFill * 0.095 + fresnel * 0.245 + pentaLit * 0.305)
                        * (0.48 + 0.52 * frontFace) * surfFade * 1.65;
        float auraAlpha = (0.028 + pentaLit * 0.065) * auraFade;

        float ptSize = (0.90 + aMeta.z * 0.72 + fresnel * 0.34) * uDpr * (2.55 / zView) * portraitZoom;
        if (isAura > 0.5) {
          ptSize = (3.2 + aMeta.z * 3.4) * uDpr * (2.55 / zView) * portraitZoom;
        }

        vColor = baseCol;
        vSoft = isAura;
        vAlpha = mix(handAlpha, auraAlpha, isAura) * (1.0 - repel * 0.28);

        gl_Position = vec4(ndc, 0.0, 1.0);
        gl_PointSize = clamp(ptSize, 1.0, 22.0 * uDpr);
      }
    `;

    const handFS = `
      precision highp float;
      varying vec3 vColor;
      varying float vAlpha;
      varying float vSoft;

      void main() {
        vec2 uv = gl_PointCoord - 0.5;
        float r2 = dot(uv, uv);
        if (r2 > 0.25) discard;
        float mask = vSoft > 0.5 ? exp(-r2 * 14.0) : smoothstep(0.25, 0.03, r2);
        float alpha = mask * vAlpha;
        gl_FragColor = vec4(vColor * alpha, alpha);
      }
    `;

    // ---- Shader 2: Floating 4D Pentachoron Particles, Ribbons & Palm Motes ----
    const pentaVS = `
      precision highp float;
      attribute vec3 aPos;
      attribute vec4 aCol;
      attribute float aSize;

      uniform float uAspect;
      uniform float uDpr;
      uniform vec2 uTilt;
      uniform vec2 uPtr;
      uniform float uPtrActive;
      uniform float uScroll;
      uniform float uTime;

      varying vec4 vCol;

      void main() {
        vec3 p = aPos;
        p.y -= uScroll * 0.10;

        float yaw = uTilt.x + sin(uTime * 0.30) * 0.022;
        float pitch = uTilt.y + uScroll * 0.08;
        vec3 pivot = vec3(0.0, -0.22, -0.68);
        vec3 rel = p - pivot;
        float cy = cos(yaw), sy = sin(yaw);
        float cp = cos(pitch), sp = sin(pitch);

        vec3 pr = vec3(rel.x * cy + rel.z * sy, rel.y, -rel.x * sy + rel.z * cy);
        vec3 p2 = vec3(pr.x, pr.y * cp - pr.z * sp, pr.y * sp + pr.z * cp) + pivot;

        float camDist = 2.94;
        float zView = camDist - p2.z;
        float portraitZoom = clamp(uAspect * 1.12, 0.52, 1.0);
        float fovScale = 1.48 * portraitZoom;
        vec2 ndc = vec2(p2.x / (zView * uAspect), p2.y / zView) * fovScale;
        ndc.y += mix(0.20, 0.04, smoothstep(0.55, 1.0, uAspect));

        vec2 toPtr = ndc - uPtr;
        vec2 toPtrScaled = vec2(toPtr.x * uAspect, toPtr.y);
        float ptrDist = length(toPtrScaled);
        float repel = smoothstep(0.18, 0.0, ptrDist) * uPtrActive;
        if (ptrDist > 0.0005 && repel > 0.0) {
          vec2 dir = toPtrScaled / ptrDist;
          ndc += vec2(dir.x / uAspect, dir.y) * (repel * repel * 0.08);
        }

        vCol = aCol;
        gl_Position = vec4(ndc, 0.0, 1.0);
        gl_PointSize = clamp(aSize * uDpr * (2.5 / zView), 1.2, 22.0 * uDpr);
      }
    `;

    const pentaFS = `
      precision highp float;
      varying vec4 vCol;
      void main() {
        vec2 uv = gl_PointCoord - 0.5;
        float r2 = dot(uv, uv);
        if (r2 > 0.25) discard;
        float core = exp(-r2 * 18.0);
        float halo = smoothstep(0.25, 0.0, r2) * 0.45;
        float a = (core + halo) * vCol.a;
        gl_FragColor = vec4(vCol.rgb * a, a);
      }
    `;

    // ---- Shader 3: Crisp Pentachoron 4D Wireframe Filaments ----
    const lineVS = `
      precision highp float;
      attribute vec3 aPos;
      attribute vec4 aCol;
      uniform float uAspect;
      uniform vec2 uTilt;
      uniform float uScroll;
      uniform float uTime;
      varying vec4 vCol;

      void main() {
        vec3 p = aPos;
        p.y -= uScroll * 0.10;
        float yaw = uTilt.x + sin(uTime * 0.30) * 0.022;
        float pitch = uTilt.y + uScroll * 0.08;
        vec3 pivot = vec3(0.0, -0.22, -0.68);
        vec3 rel = p - pivot;
        float cy = cos(yaw), sy = sin(yaw);
        float cp = cos(pitch), sp = sin(pitch);
        vec3 pr = vec3(rel.x * cy + rel.z * sy, rel.y, -rel.x * sy + rel.z * cy);
        vec3 p2 = vec3(pr.x, pr.y * cp - pr.z * sp, pr.y * sp + pr.z * cp) + pivot;
        float zView = 2.94 - p2.z;
        float portraitZoom = clamp(uAspect * 1.12, 0.52, 1.0);
        vec2 ndc = vec2(p2.x / (zView * uAspect), p2.y / zView) * (1.48 * portraitZoom);
        ndc.y += mix(0.20, 0.04, smoothstep(0.55, 1.0, uAspect));
        vCol = aCol;
        gl_Position = vec4(ndc, 0.0, 1.0);
      }
    `;

    const lineFS = `
      precision highp float;
      varying vec4 vCol;
      void main() {
        gl_FragColor = vec4(vCol.rgb * vCol.a, vCol.a);
      }
    `;

    const handProg = createProgram(handVS, handFS);
    const pentaProg = createProgram(pentaVS, pentaFS);
    const lineProg = createProgram(lineVS, lineFS);

    const handPosBuf = gl.createBuffer();
    const handNormBuf = gl.createBuffer();
    const handMetaBuf = gl.createBuffer();

    const PENTA_STEP = 2;
    const RIBBON_STEP = 2;
    const MOTE_STEP = 2;
    const pentaFallbackCount = Math.ceil(PENTA_SAMPLES.length / PENTA_STEP);
    const ribbonFallbackCount = Math.ceil(RIBBON_COUNT / RIBBON_STEP);
    const moteFallbackCount = Math.ceil(MOTE_COUNT / MOTE_STEP);
    const totalPentaPts = pentaFallbackCount + ribbonFallbackCount + moteFallbackCount;
    const pentaPosArr = new Float32Array(totalPentaPts * 3);
    const pentaColArr = new Float32Array(totalPentaPts * 4);
    const pentaSizeArr = new Float32Array(totalPentaPts);

    const pentaPosBuf = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, pentaPosBuf);
    gl.bufferData(gl.ARRAY_BUFFER, pentaPosArr.byteLength, gl.DYNAMIC_DRAW);
    const pentaColBuf = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, pentaColBuf);
    gl.bufferData(gl.ARRAY_BUFFER, pentaColArr.byteLength, gl.DYNAMIC_DRAW);
    const pentaSizeBuf = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, pentaSizeBuf);
    gl.bufferData(gl.ARRAY_BUFFER, pentaSizeArr.byteLength, gl.DYNAMIC_DRAW);

    const linePosArr = new Float32Array(PENTA_EDGES.length * 2 * 3);
    const lineColArr = new Float32Array(PENTA_EDGES.length * 2 * 4);
    const linePosBuf = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, linePosBuf);
    gl.bufferData(gl.ARRAY_BUFFER, linePosArr.byteLength, gl.DYNAMIC_DRAW);
    const lineColBuf = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, lineColBuf);
    gl.bufferData(gl.ARRAY_BUFFER, lineColArr.byteLength, gl.DYNAMIC_DRAW);

    const hLoc = {
      aPos: gl.getAttribLocation(handProg, "aPos"),
      aNorm: gl.getAttribLocation(handProg, "aNorm"),
      aMeta: gl.getAttribLocation(handProg, "aMeta"),
      uTime: gl.getUniformLocation(handProg, "uTime"),
      uAspect: gl.getUniformLocation(handProg, "uAspect"),
      uDpr: gl.getUniformLocation(handProg, "uDpr"),
      uTilt: gl.getUniformLocation(handProg, "uTilt"),
      uPtr: gl.getUniformLocation(handProg, "uPtr"),
      uPtrActive: gl.getUniformLocation(handProg, "uPtrActive"),
      uScroll: gl.getUniformLocation(handProg, "uScroll"),
      uPentaPos: gl.getUniformLocation(handProg, "uPentaPos"),
    };

    const pLoc = {
      aPos: gl.getAttribLocation(pentaProg, "aPos"),
      aCol: gl.getAttribLocation(pentaProg, "aCol"),
      aSize: gl.getAttribLocation(pentaProg, "aSize"),
      uAspect: gl.getUniformLocation(pentaProg, "uAspect"),
      uDpr: gl.getUniformLocation(pentaProg, "uDpr"),
      uTilt: gl.getUniformLocation(pentaProg, "uTilt"),
      uPtr: gl.getUniformLocation(pentaProg, "uPtr"),
      uPtrActive: gl.getUniformLocation(pentaProg, "uPtrActive"),
      uScroll: gl.getUniformLocation(pentaProg, "uScroll"),
      uTime: gl.getUniformLocation(pentaProg, "uTime"),
    };

    const lLoc = {
      aPos: gl.getAttribLocation(lineProg, "aPos"),
      aCol: gl.getAttribLocation(lineProg, "aCol"),
      uAspect: gl.getUniformLocation(lineProg, "uAspect"),
      uTilt: gl.getUniformLocation(lineProg, "uTilt"),
      uScroll: gl.getUniformLocation(lineProg, "uScroll"),
      uTime: gl.getUniformLocation(lineProg, "uTime"),
    };

    // Load clean sculpted 3D cupped hand cloud asynchronously
    loadHandCloud(1600)
      .then((cloud) => {
        gl.bindBuffer(gl.ARRAY_BUFFER, handPosBuf);
        gl.bufferData(gl.ARRAY_BUFFER, cloud.pos, gl.STATIC_DRAW);
        gl.bindBuffer(gl.ARRAY_BUFFER, handNormBuf);
        gl.bufferData(gl.ARRAY_BUFFER, cloud.norm, gl.STATIC_DRAW);
        gl.bindBuffer(gl.ARRAY_BUFFER, handMetaBuf);
        gl.bufferData(gl.ARRAY_BUFFER, cloud.meta, gl.STATIC_DRAW);
        handCount = cloud.count;
        handSurfCount = cloud.surfCount;
        renderScene(elapsed);
      })
      .catch((err) => {
        console.error("Failed to load hand-cloud.bin:", err);
      });

    renderScene = function renderWebGL(t) {
      const w = canvas.width;
      const h = canvas.height;
      if (!w || !h) return;

      const { camYaw, camPitch } = updateViewState();

      // Layer 1: Cosmic Entity backdrop (locked to shared vantage angle)
      renderCosmicEntity(t, camYaw, camPitch, scrollNorm);

      // Layer 2: Midground MORPHEUS wordmark coupled in 3D perspective parallax
      updateWordmark(t, camYaw, camPitch, w, h);

      const aspect = w / h;
      const { verts3D, center } = computePentachoron3D(t, dragX, dragY, scrollNorm);

      gl.viewport(0, 0, w, h);
      gl.clearColor(0, 0, 0, 0);
      gl.depthMask(true);
      gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
      gl.enable(gl.BLEND);
      gl.blendFunc(gl.ONE, gl.ONE);

      // 1. Draw Real Sculpted 3D Particle Hand
      if (handCount > 0) {
        gl.useProgram(handProg);
        gl.uniform1f(hLoc.uTime, t);
        gl.uniform1f(hLoc.uAspect, aspect);
        gl.uniform1f(hLoc.uDpr, dpr);
        gl.uniform2f(hLoc.uTilt, camYaw, camPitch);
        gl.uniform2f(hLoc.uPtr, smoothPtrX, smoothPtrY);
        gl.uniform1f(hLoc.uPtrActive, ptrActive);
        gl.uniform1f(hLoc.uScroll, scrollNorm);
        gl.uniform3f(hLoc.uPentaPos, center[0], center[1], center[2]);

        gl.bindBuffer(gl.ARRAY_BUFFER, handPosBuf);
        gl.enableVertexAttribArray(hLoc.aPos);
        gl.vertexAttribPointer(hLoc.aPos, 3, gl.FLOAT, false, 0, 0);

        gl.bindBuffer(gl.ARRAY_BUFFER, handNormBuf);
        gl.enableVertexAttribArray(hLoc.aNorm);
        gl.vertexAttribPointer(hLoc.aNorm, 3, gl.FLOAT, false, 0, 0);

        gl.bindBuffer(gl.ARRAY_BUFFER, handMetaBuf);
        gl.enableVertexAttribArray(hLoc.aMeta);
        gl.vertexAttribPointer(hLoc.aMeta, 3, gl.FLOAT, false, 0, 0);

        // Single additive surface pass (boosted in vertex shader) halves fragment
        // overdraw vs drawing the 17.5k hand cloud twice every frame.
        gl.disable(gl.DEPTH_TEST);
        gl.depthMask(false);
        gl.drawArrays(gl.POINTS, 0, handCount);

        gl.disableVertexAttribArray(hLoc.aNorm);
        gl.disableVertexAttribArray(hLoc.aMeta);
      }

      // 2. Draw 4D Pentachoron Wireframe Filaments
      let li = 0;
      for (let e = 0; e < PENTA_EDGES.length; e++) {
        const va = verts3D[PENTA_EDGES[e][0]];
        const vb = verts3D[PENTA_EDGES[e][1]];
        const wa = Math.max(0, Math.min(1, (va[3] + 1) * 0.5));
        const wb = Math.max(0, Math.min(1, (vb[3] + 1) * 0.5));

        linePosArr[li * 3] = va[0];
        linePosArr[li * 3 + 1] = va[1];
        linePosArr[li * 3 + 2] = va[2];
        lineColArr[li * 4] = 0.78 + wa * 0.16;
        lineColArr[li * 4 + 1] = 0.72 + wa * 0.25;
        lineColArr[li * 4 + 2] = 0.99 - wa * 0.52;
        lineColArr[li * 4 + 3] = 0.24 + wa * 0.54;
        li++;

        linePosArr[li * 3] = vb[0];
        linePosArr[li * 3 + 1] = vb[1];
        linePosArr[li * 3 + 2] = vb[2];
        lineColArr[li * 4] = 0.78 + wb * 0.16;
        lineColArr[li * 4 + 1] = 0.72 + wb * 0.25;
        lineColArr[li * 4 + 2] = 0.99 - wb * 0.52;
        lineColArr[li * 4 + 3] = 0.24 + wb * 0.54;
        li++;
      }

      gl.useProgram(lineProg);
      gl.uniform1f(lLoc.uAspect, aspect);
      gl.uniform2f(lLoc.uTilt, camYaw, camPitch);
      gl.uniform1f(lLoc.uScroll, scrollNorm);
      gl.uniform1f(lLoc.uTime, t);

      gl.bindBuffer(gl.ARRAY_BUFFER, linePosBuf);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, linePosArr);
      gl.enableVertexAttribArray(lLoc.aPos);
      gl.vertexAttribPointer(lLoc.aPos, 3, gl.FLOAT, false, 0, 0);

      gl.bindBuffer(gl.ARRAY_BUFFER, lineColBuf);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, lineColArr);
      gl.enableVertexAttribArray(lLoc.aCol);
      gl.vertexAttribPointer(lLoc.aCol, 4, gl.FLOAT, false, 0, 0);

      gl.drawArrays(gl.LINES, 0, PENTA_EDGES.length * 2);
      gl.disableVertexAttribArray(lLoc.aCol);

      // 3. Update & Draw 4D Pentachoron Particles + Swirling Orbital Ribbons + Palm Motes
      let pi = 0;
      for (let i = 0; i < PENTA_SAMPLES.length; i += PENTA_STEP) {
        const s = PENTA_SAMPLES[i];
        const va = verts3D[s.a], vb = verts3D[s.b], vc = verts3D[s.c];
        const px = va[0] * s.u + vb[0] * s.v + vc[0] * s.w + s.jitter[0];
        const py = va[1] * s.u + vb[1] * s.v + vc[1] * s.w + s.jitter[1];
        const pz = va[2] * s.u + vb[2] * s.v + vc[2] * s.w + s.jitter[2];
        const w4 = va[3] * s.u + vb[3] * s.v + vc[3] * s.w;
        const wn = Math.max(0, Math.min(1, (w4 + 1) * 0.5));
        const shimmer = 0.84 + 0.16 * Math.sin(t * 1.45 + s.phase);

        pentaPosArr[pi * 3] = px;
        pentaPosArr[pi * 3 + 1] = py;
        pentaPosArr[pi * 3 + 2] = pz;

        if (s.kind === 2) {
          pentaColArr[pi * 4] = 0.94;
          pentaColArr[pi * 4 + 1] = 0.98;
          pentaColArr[pi * 4 + 2] = 0.36 + (1 - wn) * 0.58;
          pentaColArr[pi * 4 + 3] = (0.48 + wn * 0.46) * shimmer;
          pentaSizeArr[pi] = s.size * (2.6 + wn * 2.2);
        } else if (s.kind === 0) {
          pentaColArr[pi * 4] = 0.82 + wn * 0.14;
          pentaColArr[pi * 4 + 1] = 0.78 + wn * 0.19;
          pentaColArr[pi * 4 + 2] = 1.0 - wn * 0.54;
          pentaColArr[pi * 4 + 3] = (0.34 + wn * 0.54) * shimmer;
          pentaSizeArr[pi] = s.size * (1.8 + wn * 1.1);
        } else {
          pentaColArr[pi * 4] = 0.78 + wn * 0.14;
          pentaColArr[pi * 4 + 1] = 0.72 + wn * 0.22;
          pentaColArr[pi * 4 + 2] = 1.0 - wn * 0.28;
          pentaColArr[pi * 4 + 3] = (0.14 + wn * 0.20) * shimmer;
          pentaSizeArr[pi] = s.size * 1.65;
        }
        pi++;
      }

      for (let i = 0; i < RIBBON_COUNT; i += RIBBON_STEP) {
        const r = RIBBONS[i];
        const ang = r.theta + t * r.speed;
        const rad = r.radius + Math.sin(ang * 3.0 + t * 1.4) * 0.024;
        const lx = Math.cos(ang) * rad;
        const lz = Math.sin(ang) * rad;
        const ly = r.spreadY + Math.sin(ang * 2.0 + r.phase) * 0.03;

        let rx, ry, rz;
        if (r.band === 0) {
          rx = lx;
          ry = ly * 0.94 - lz * 0.34 - 0.05;
          rz = ly * 0.34 + lz * 0.94;
        } else if (r.band === 1) {
          rx = lx * 0.92 + ly * 0.2;
          ry = ly * 0.86 + lz * 0.51;
          rz = -ly * 0.51 + lz * 0.86;
        } else {
          rx = lx * 0.72 - ly * 0.69;
          ry = lx * 0.69 + ly * 0.72;
          rz = lz;
        }

        const pulse = 0.65 + 0.35 * Math.sin(ang * 2.0 - t * 2.2 + r.phase);
        const frontBoost = Math.max(0.25, Math.min(1.0, (rz + 0.65) / 1.15));

        pentaPosArr[pi * 3] = center[0] + rx;
        pentaPosArr[pi * 3 + 1] = center[1] + ry;
        pentaPosArr[pi * 3 + 2] = center[2] + rz;

        if (r.band === 0) {
          pentaColArr[pi * 4] = 0.87;
          pentaColArr[pi * 4 + 1] = 0.80;
          pentaColArr[pi * 4 + 2] = 1.00;
          pentaColArr[pi * 4 + 3] = 0.56 * pulse * frontBoost;
        } else if (r.band === 1) {
          pentaColArr[pi * 4] = 0.91;
          pentaColArr[pi * 4 + 1] = 0.96;
          pentaColArr[pi * 4 + 2] = 0.38;
          pentaColArr[pi * 4 + 3] = 0.46 * pulse * frontBoost;
        } else {
          pentaColArr[pi * 4] = 0.94;
          pentaColArr[pi * 4 + 1] = 0.93;
          pentaColArr[pi * 4 + 2] = 1.00;
          pentaColArr[pi * 4 + 3] = 0.34 * pulse * frontBoost;
        }
        pentaSizeArr[pi] = r.size * (1.25 + frontBoost * 0.9);
        pi++;
      }

      for (let i = 0; i < MOTE_COUNT; i += MOTE_STEP) {
        const m = MOTES[i];
        const prog = (t * m.speed + m.offset) % 1.0;
        const ang = m.angle + prog * 1.9 + t * 0.18;
        const rad = m.radius * (1.0 - prog * 0.45);
        const mx = center[0] + Math.cos(ang) * rad * 0.72;
        const mz = center[2] + Math.sin(ang) * rad * 0.60;
        const my = -0.68 + prog * (center[1] + 0.68 + 0.34);
        const fade = Math.sin(prog * Math.PI);

        pentaPosArr[pi * 3] = mx;
        pentaPosArr[pi * 3 + 1] = my;
        pentaPosArr[pi * 3 + 2] = mz;

        pentaColArr[pi * 4] = 0.88;
        pentaColArr[pi * 4 + 1] = 0.92;
        pentaColArr[pi * 4 + 2] = 0.56 + (1 - prog) * 0.40;
        pentaColArr[pi * 4 + 3] = fade * 0.34;
        pentaSizeArr[pi] = m.size * 1.65;
        pi++;
      }

      gl.useProgram(pentaProg);
      gl.uniform1f(pLoc.uAspect, aspect);
      gl.uniform1f(pLoc.uDpr, dpr);
      gl.uniform2f(pLoc.uTilt, camYaw, camPitch);
      gl.uniform2f(pLoc.uPtr, smoothPtrX, smoothPtrY);
      gl.uniform1f(pLoc.uPtrActive, ptrActive);
      gl.uniform1f(pLoc.uScroll, scrollNorm);
      gl.uniform1f(pLoc.uTime, t);

      gl.bindBuffer(gl.ARRAY_BUFFER, pentaPosBuf);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, pentaPosArr);
      gl.enableVertexAttribArray(pLoc.aPos);
      gl.vertexAttribPointer(pLoc.aPos, 3, gl.FLOAT, false, 0, 0);

      gl.bindBuffer(gl.ARRAY_BUFFER, pentaColBuf);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, pentaColArr);
      gl.enableVertexAttribArray(pLoc.aCol);
      gl.vertexAttribPointer(pLoc.aCol, 4, gl.FLOAT, false, 0, 0);

      gl.bindBuffer(gl.ARRAY_BUFFER, pentaSizeBuf);
      gl.bufferSubData(gl.ARRAY_BUFFER, 0, pentaSizeArr);
      gl.enableVertexAttribArray(pLoc.aSize);
      gl.vertexAttribPointer(pLoc.aSize, 1, gl.FLOAT, false, 0, 0);

      gl.drawArrays(gl.POINTS, 0, pi);
      gl.disableVertexAttribArray(pLoc.aCol);
      gl.disableVertexAttribArray(pLoc.aSize);
    };
  } else {
    // 2D Canvas fallback if WebGL is disabled
    const ctx2d = canvas.getContext("2d");
    let fallbackPts = null;
    loadHandCloud(0)
      .then((cloud) => {
        fallbackPts = cloud;
        renderScene(elapsed);
      })
      .catch(() => {});

    renderScene = function render2DFallback(t) {
      if (!ctx2d) return;
      const w = canvas.width;
      const h = canvas.height;
      if (!w || !h) return;
      ctx2d.clearRect(0, 0, w, h);

      orbitYaw += (targetOrbitYaw - orbitYaw) * 0.14;
      orbitPitch += (targetOrbitPitch - orbitPitch) * 0.14;
      renderCosmicEntity(t, orbitYaw, orbitPitch, scrollNorm);
      const scale = h * 0.78;
      const cx = w * 0.5;
      const cy = h * 0.5;
      const cyw = Math.cos(orbitYaw), syw = Math.sin(orbitYaw);
      const cpi = Math.cos(orbitPitch), spi = Math.sin(orbitPitch);
      const project2d = (x, y, z) => {
        const rx = x, ry = y + 0.22, rz = z + 0.68;
        const x1 = rx * cyw + rz * syw;
        const z1 = -rx * syw + rz * cyw;
        const y2 = ry * cpi - z1 * spi - 0.22;
        const z2 = ry * spi + z1 * cpi - 0.68;
        const zView = 2.94 - z2;
        return { x: cx + (x1 / zView) * scale, y: cy - (y2 / zView) * scale };
      };

      if (fallbackPts) {
        const stride = 6;
        for (let i = 0; i < fallbackPts.surfCount; i += stride) {
          const px = fallbackPts.pos[i * 3];
          const py = fallbackPts.pos[i * 3 + 1];
          const pz = fallbackPts.pos[i * 3 + 2];
          const pt = project2d(px, py, pz);
          ctx2d.fillStyle = px > 0.55 ? "rgba(231, 246, 59, 0.55)" : "rgba(218, 206, 255, 0.75)";
          ctx2d.fillRect(pt.x, pt.y, 1.8 * dpr, 1.8 * dpr);
        }
      }

      const { verts3D } = computePentachoron3D(t, dragX, dragY, scrollNorm);
      const pts2d = verts3D.map(([x, y, z]) => project2d(x, y, z));
      ctx2d.lineWidth = 1.6 * dpr;
      for (const [a, b] of PENTA_EDGES) {
        ctx2d.strokeStyle = "rgba(231, 246, 59, 0.8)";
        ctx2d.beginPath();
        ctx2d.moveTo(pts2d[a].x, pts2d[a].y);
        ctx2d.lineTo(pts2d[b].x, pts2d[b].y);
        ctx2d.stroke();
      }
      for (const v of pts2d) {
        ctx2d.fillStyle = "#e7f63b";
        ctx2d.beginPath();
        ctx2d.arc(v.x, v.y, 3.2 * dpr, 0, Math.PI * 2);
        ctx2d.fill();
      }
    };
    }
  }

  function renderGpuFrame(t) {
    if (!gpuScene) return;
    const w = canvas.width;
    const h = canvas.height;
    if (!w || !h) return;

    const { camYaw, camPitch } = updateViewState();
    updateWordmark(t, camYaw, camPitch, w, h);

    const entityW = entityCanvas ? entityCanvas.width : w;
    const entityH = entityCanvas ? entityCanvas.height : h;
    const frame = computeEntityFrame(entityW, entityH, camYaw, camPitch, scrollNorm, t);

    gpuScene.render({
      time: t,
      dpr,
      camYaw,
      camPitch,
      scroll: scrollNorm,
      aspect: w / h,
      ptrX: smoothPtrX,
      ptrY: smoothPtrY,
      ptrActive,
      frame,
      pentaRot: [
        t * 0.42 + 0.92 + dragX + scrollNorm * 1.4,
        t * 0.28 + 0.68 + dragY,
        t * 0.35 + 0.52,
        t * 0.18 + 0.36,
      ],
      center: [0, -0.18 + Math.sin(t * 1.25) * 0.020 + scrollNorm * 0.14, 0.48],
    });
  }

  function stopFrame() {
    if (rafId) {
      cancelAnimationFrame(rafId);
      rafId = 0;
    }
  }

  function tick(ts) {
    rafId = 0;
    if (!shouldAnimate()) return;
    if (!lastTs) lastTs = ts;
    const dt = Math.min(0.05, (ts - lastTs) / 1000);
    lastTs = ts;
    lastFrameDt = Math.max(0.004, dt);
    elapsed += dt;
    renderScene(elapsed);
    rafId = requestAnimationFrame(tick);
  }

  function scheduleFrame() {
    if (!shouldAnimate() || rafId) return;
    syncCanvasSize();
    lastTs = 0;
    rafId = requestAnimationFrame(tick);
  }

  if (toggleBtn) {
    toggleBtn.addEventListener("click", () => {
      running = !running;
      syncToggleLabel();
      if (running) {
        scheduleFrame();
      } else {
        stopFrame();
        renderScene(elapsed);
      }
    });
  }

  const visibilityObserver =
    "IntersectionObserver" in window
      ? new IntersectionObserver(
          ([entry]) => {
            onScreen = entry.isIntersecting;
            if (onScreen) scheduleFrame();
            else stopFrame();
          },
          { threshold: 0 }
        )
      : null;
  if (visibilityObserver) visibilityObserver.observe(canvas);

  document.addEventListener("visibilitychange", () => {
    pageVisible = !document.hidden;
    if (pageVisible) scheduleFrame();
    else stopFrame();
  });

  if ("ResizeObserver" in window) {
    new ResizeObserver(() => {
      syncCanvasSize();
      if (!running) renderScene(elapsed);
    }).observe(canvas);
  } else {
    window.addEventListener("resize", () => {
      syncCanvasSize();
      if (!running) renderScene(elapsed);
    });
  }

  syncCanvasSize();

  function initFallbackNow() {
    startFallback();
    syncCanvasSize();
    renderScene(elapsed);
    if (shouldAnimate()) scheduleFrame();
  }

  if (navigator.gpu) {
    navigator.gpu
      .requestAdapter({ powerPreference: "high-performance" })
      .then((adapter) => {
        if (!adapter) throw new Error("No suitable WebGPU adapter");
        return import("./gpu-scene.js?v=13");
      })
      .then(({ createGpuScene }) =>
        createGpuScene({
          entityCanvas,
          dioramaCanvas: canvas,
          tendrils: TENDRILS,
          entityParticles: ENTITY_RIM_PTS,
          pentaVerts4D: PENTA_VERTS_4D,
          pentaEdges: PENTA_EDGES,
          pentaSamples: PENTA_SAMPLES,
          ribbons: RIBBONS,
          motes: MOTES,
          bakeEntityBody: (ctx, w, h) => {
            const f = computeEntityFrame(w, h, 0, 0, 0, 0);
            drawEntityBase2D(ctx, f, 0);
          },
          bakeEntityEyes: (ctx, w, h) => {
            const f = computeEntityFrame(w, h, 0, 0, 0, 0);
            drawEntityEyes2D(ctx, f, 0);
          },
          onError: (err) => console.error("WebGPU scene error:", err),
        })
      )
      .then((scene) => {
        gpuScene = scene;
        renderScene = renderGpuFrame;
        renderScene(elapsed);
        if (shouldAnimate()) scheduleFrame();
        loadHandCloud(1600)
          .then((cloud) => {
            scene.uploadHand(cloud);
            renderScene(elapsed);
          })
          .catch((err) => console.error("Failed to load hand-cloud.bin:", err));
      })
      .catch((err) => {
        console.warn("WebGPU unavailable, using WebGL/2D fallback:", err);
        initFallbackNow();
      });
  } else {
    initFallbackNow();
  }
})();
