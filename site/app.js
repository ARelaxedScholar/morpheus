/* Morpheus Landing Page Scripts
 * 1. Interactive 4D Pentachoron (regular 5-cell in R^4) ported from morpheus-cli/src/tui.rs
 * 2. Accessible WAI-ARIA tabs with keyboard navigation + hidden="until-found" beforematch sync
 * 3. Copy-to-clipboard buttons, TUI live theme switcher, and Ctrl+T resume-view toggle
 */

(() => {
  "use strict";

  // ---------------------------------------------------------------------------
  // 1. Accessible Tabs (install methods + interactive TUI simulator)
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
          if (selected) {
            panel.removeAttribute("hidden");
          } else {
            panel.setAttribute("hidden", "until-found");
          }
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
  // 2. Copy Buttons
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
  // 3. TUI Live Theme Switcher & Ctrl+T Resume View Toggle
  // ---------------------------------------------------------------------------
  const tuiShell = document.getElementById("tui-shell");
  if (tuiShell) {
    const swatches = Array.from(tuiShell.querySelectorAll(".swatch-btn"));
    swatches.forEach((btn) => {
      btn.addEventListener("click", () => {
        const theme = btn.getAttribute("data-theme") || "morpheus";
        tuiShell.setAttribute("data-tui-theme", theme);
        swatches.forEach((b) =>
          b.setAttribute("aria-pressed", String(b === btn))
        );
      });
    });
  }

  const resumeToggle = document.getElementById("resume-view-toggle");
  const resumeFull = document.getElementById("resume-full-view");
  const resumeAgent = document.getElementById("resume-agent-view");
  if (resumeToggle && resumeFull && resumeAgent) {
    let showingAgent = false;
    resumeToggle.addEventListener("click", () => {
      showingAgent = !showingAgent;
      resumeFull.hidden = showingAgent;
      resumeAgent.hidden = !showingAgent;
      resumeToggle.textContent = showingAgent
        ? "Toggle Ctrl+T: Agent Context"
        : "Toggle Ctrl+T: Full View";
    });
  }

  // ---------------------------------------------------------------------------
  // 4. Real-Time 4D Pentachoron (Regular 5-Cell) Canvas
  //    Exact regular simplex vertices in R^4 (normalized to unit 4-sphere)
  //    rotating in XW, YW, and XZ planes with 4D -> 3D -> 2D perspective.
  // ---------------------------------------------------------------------------
  const canvas = document.getElementById("pentachoron-canvas");
  const toggleBtn = document.getElementById("polytope-toggle");
  if (!canvas || !canvas.getContext) return;

  const ctx = canvas.getContext("2d");
  const invSqrt5 = 1 / Math.sqrt(5);
  const baseVerts = [
    [1, 1, 1, -invSqrt5],
    [1, -1, -1, -invSqrt5],
    [-1, 1, -1, -invSqrt5],
    [-1, -1, 1, -invSqrt5],
    [0, 0, 0, Math.sqrt(5) - invSqrt5],
  ].map(([x, y, z, w]) => {
    const len = Math.hypot(x, y, z, w);
    return [x / len, y / len, z / len, w / len];
  });

  // All 10 edges of the complete graph K_5 (the 5-cell wireframe)
  const edges = [];
  for (let i = 0; i < 5; i++) {
    for (let j = i + 1; j < 5; j++) {
      edges.push([i, j]);
    }
  }

  const reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)");
  let running = !reducedMotion.matches;
  let elapsed = 1.25;
  let lastTs = 0;
  let rafId = 0;
  let dpr = Math.min(window.devicePixelRatio || 1, 2);
  let onScreen = true;
  let pageVisible = !document.hidden;
  let dragOffsetX = 0;
  let dragOffsetY = 0;
  let dragging = false;
  let lastPtrX = 0;
  let lastPtrY = 0;

  // Only animate while the canvas is actually visible: a 4D projection at
  // 60fps is pointless work once the hero has scrolled out of view or the tab
  // is hidden. `scheduleFrame` restarts the loop when either becomes true again
  // and resets `lastTs` so the rotation does not jump forward.
  const shouldAnimate = () => running && onScreen && pageVisible;

  function syncToggleLabel() {
    if (toggleBtn) {
      toggleBtn.textContent = running ? "Pause" : "Play";
    }
  }
  syncToggleLabel();

  function stopFrame() {
    if (rafId) {
      cancelAnimationFrame(rafId);
      rafId = 0;
    }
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
        renderFrame(elapsed);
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

  canvas.addEventListener("pointerdown", (e) => {
    dragging = true;
    lastPtrX = e.clientX;
    lastPtrY = e.clientY;
    canvas.setPointerCapture(e.pointerId);
  });

  canvas.addEventListener("pointermove", (e) => {
    if (!dragging) return;
    const dx = e.clientX - lastPtrX;
    const dy = e.clientY - lastPtrY;
    lastPtrX = e.clientX;
    lastPtrY = e.clientY;
    dragOffsetX += dx * 0.01;
    dragOffsetY += dy * 0.01;
    if (!running) renderFrame(elapsed);
  });

  const endDrag = () => {
    dragging = false;
  };
  canvas.addEventListener("pointerup", endDrag);
  canvas.addEventListener("pointercancel", endDrag);

  function syncCanvasSize() {
    dpr = Math.min(window.devicePixelRatio || 1, 2);
    const rect = canvas.getBoundingClientRect();
    const w = Math.max(1, Math.round(rect.width * dpr));
    const h = Math.max(1, Math.round(rect.height * dpr));
    if (canvas.width !== w || canvas.height !== h) {
      canvas.width = w;
      canvas.height = h;
    }
  }

  function renderFrame(t) {
    const w = canvas.width;
    const h = canvas.height;
    if (!w || !h) return;
    ctx.clearRect(0, 0, w, h);

    const aXW = t * 0.52 + dragOffsetX;
    const aYW = t * 0.34 + dragOffsetY;
    const aXZ = t * 0.41;

    const cXW = Math.cos(aXW), sXW = Math.sin(aXW);
    const cYW = Math.cos(aYW), sYW = Math.sin(aYW);
    const cXZ = Math.cos(aXZ), sXZ = Math.sin(aXZ);

    const scale = Math.min(w, h) * 0.44;
    const cx = w * 0.5;
    // Keep the bob offset tied to `elapsed` rather than to `running`; otherwise
    // pausing snaps the projection vertically by up to 6px.
    const cy = h * 0.5 + Math.sin(t * 1.1) * 6 * dpr;

    const projected = baseVerts.map(([vx, vy, vz, vw]) => {
      // XW rotation
      const x1 = vx * cXW - vw * sXW;
      const w1 = vx * sXW + vw * cXW;
      // YW rotation
      const y1 = vy * cYW - w1 * sYW;
      const w2 = vy * sYW + w1 * cYW;
      // XZ rotation
      const x2 = x1 * cXZ - vz * sXZ;
      const z2 = x1 * sXZ + vz * cXZ;

      // 4D -> 3D perspective
      const p4 = 2.35 / (2.35 - w2);
      const x3 = x2 * p4;
      const y3 = y1 * p4;
      const z3 = z2 * p4;

      // 3D -> 2D perspective
      const p3 = 3.2 / (3.2 - z3 * 0.55);
      return {
        x: cx + x3 * scale * p3 * 0.68,
        y: cy + y3 * scale * p3 * 0.68,
        depth: (w2 + z2 * 0.5) * 0.65,
      };
    });

    // Subtle concentric 4-sphere reference ring
    ctx.save();
    ctx.strokeStyle = "rgba(45, 212, 191, 0.09)";
    ctx.lineWidth = 1 * dpr;
    ctx.beginPath();
    ctx.arc(cx, cy, scale * 0.86, 0, Math.PI * 2);
    ctx.stroke();
    ctx.restore();

    // Sort edges back-to-front by average 4D depth
    const sortedEdges = edges
      .map(([i, j]) => ({
        a: projected[i],
        b: projected[j],
        depth: (projected[i].depth + projected[j].depth) * 0.5,
      }))
      .sort((u, v) => u.depth - v.depth);

    for (const edge of sortedEdges) {
      const tNorm = Math.max(0, Math.min(1, (edge.depth + 1) * 0.5));
      const grad = ctx.createLinearGradient(edge.a.x, edge.a.y, edge.b.x, edge.b.y);
      const alpha = 0.22 + tNorm * 0.72;
      grad.addColorStop(0, `rgba(167, 139, 250, ${alpha.toFixed(3)})`);
      grad.addColorStop(0.5, `rgba(125, 211, 252, ${alpha.toFixed(3)})`);
      grad.addColorStop(1, `rgba(45, 212, 191, ${alpha.toFixed(3)})`);

      ctx.strokeStyle = grad;
      ctx.lineWidth = (1.1 + tNorm * 1.9) * dpr;
      ctx.lineCap = "round";
      ctx.beginPath();
      ctx.moveTo(edge.a.x, edge.a.y);
      ctx.lineTo(edge.b.x, edge.b.y);
      ctx.stroke();
    }

    // Vertices sorted back-to-front
    const sortedVerts = [...projected].sort((u, v) => u.depth - v.depth);
    for (const v of sortedVerts) {
      const tNorm = Math.max(0, Math.min(1, (v.depth + 1) * 0.5));
      const r = (3.2 + tNorm * 3.2) * dpr;

      // Soft radial glow
      const glow = ctx.createRadialGradient(v.x, v.y, 0, v.x, v.y, r * 3.4);
      glow.addColorStop(0, `rgba(45, 212, 191, ${(0.25 + tNorm * 0.35).toFixed(3)})`);
      glow.addColorStop(1, "rgba(45, 212, 191, 0)");
      ctx.fillStyle = glow;
      ctx.beginPath();
      ctx.arc(v.x, v.y, r * 3.4, 0, Math.PI * 2);
      ctx.fill();

      ctx.fillStyle = tNorm > 0.55 ? "#2dd4bf" : "#a78bfa";
      ctx.beginPath();
      ctx.arc(v.x, v.y, r, 0, Math.PI * 2);
      ctx.fill();

      ctx.fillStyle = "#e6edf3";
      ctx.beginPath();
      ctx.arc(v.x, v.y, r * 0.42, 0, Math.PI * 2);
      ctx.fill();
    }
  }

  function tick(ts) {
    rafId = 0;
    if (!shouldAnimate()) return;
    if (!lastTs) lastTs = ts;
    const dt = Math.min(0.05, (ts - lastTs) / 1000);
    lastTs = ts;
    elapsed += dt;
    renderFrame(elapsed);
    rafId = requestAnimationFrame(tick);
  }

  // Keep the backing store in sync with layout changes (ResizeObserver also
  // fires once on observe) instead of reading layout every animation frame.
  if ("ResizeObserver" in window) {
    new ResizeObserver(() => {
      syncCanvasSize();
      if (!running) renderFrame(elapsed);
    }).observe(canvas);
  } else {
    window.addEventListener("resize", () => {
      syncCanvasSize();
      if (!running) renderFrame(elapsed);
    });
  }

  syncCanvasSize();
  renderFrame(elapsed);
  scheduleFrame();
})();
