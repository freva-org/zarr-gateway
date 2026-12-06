// A line chart in plain SVG, for computed series (area means over time, a
// climatology): one or a few lines over labelled steps, with axes, a grid
// and a readout under the pointer. No library, so the page still loads
// nothing from elsewhere.

const SVG = "http://www.w3.org/2000/svg";
// Line colours: the page's accent first, then ones that read on both themes.
const COLOURS = ["var(--accent-strong)", "#fbbf24", "#f472b6", "#60a5fa", "#a3e635", "#c084fc", "#fb923c", "#94a3b8"];

const el = (name, attrs = {}, text) => {
  const node = document.createElementNS(SVG, name);
  for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, v);
  if (text !== undefined) node.textContent = text;
  return node;
};

// About `count` round values from `lo` to `hi`.
function ticks(lo, hi, count) {
  const raw = (hi - lo) / Math.max(1, count);
  const power = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 2.5, 5, 10].map((m) => m * power).find((s) => s >= raw) ?? raw;
  const out = [];
  for (let v = Math.floor(lo / step) * step; v <= hi + step / 2; v += step) out.push(+v.toPrecision(12));
  return out;
}

const number = (v) => {
  const a = Math.abs(v);
  if (a !== 0 && (a < 1e-3 || a >= 1e6)) return v.toExponential(2);
  return a >= 100 ? v.toFixed(1) : a >= 1 ? v.toFixed(2) : v.toPrecision(3);
};

/**
 * A chart of `series` ([{name, values}]) over `labels` (one per step),
 * titled `title` with values in `units`. Returns an element.
 */
export function chart({ title, units, labels, series }) {
  const W = 760;
  const H = 260;
  const L = 64;
  const R = 14;
  const T = 16;
  const B = 36;
  const n = labels.length;
  const box = document.createElement("figure");
  box.className = "chart";
  const caption = document.createElement("figcaption");
  caption.textContent = units ? `${title} (${units})` : title;
  box.append(caption);

  let lo = Infinity;
  let hi = -Infinity;
  for (const s of series) {
    for (const v of s.values) {
      if (Number.isFinite(v)) {
        lo = Math.min(lo, v);
        hi = Math.max(hi, v);
      }
    }
  }
  if (!Number.isFinite(lo)) {
    box.append(Object.assign(document.createElement("p"), { className: "hint", textContent: "Every value is missing." }));
    return box;
  }
  if (lo === hi) {
    lo -= Math.abs(lo) * 0.01 || 1;
    hi += Math.abs(hi) * 0.01 || 1;
  }
  const yTicks = ticks(lo, hi, 5);
  lo = Math.min(lo, yTicks[0]);
  hi = Math.max(hi, yTicks.at(-1));
  const x = (i) => L + (n === 1 ? (W - L - R) / 2 : (i * (W - L - R)) / (n - 1));
  const y = (v) => T + ((hi - v) / (hi - lo)) * (H - T - B);

  const svg = el("svg", { viewBox: `0 0 ${W} ${H}`, role: "img" });
  svg.append(el("title", {}, caption.textContent));
  const grid = el("g", { class: "grid" });
  for (const v of yTicks) {
    grid.append(el("line", { x1: L, x2: W - R, y1: y(v), y2: y(v) }));
    grid.append(el("text", { x: L - 8, y: y(v) + 4, "text-anchor": "end" }, number(v)));
  }
  // About six labels along the bottom, at steps.
  const every = Math.max(1, Math.ceil(n / 6));
  for (let i = 0; i < n; i += every) {
    grid.append(el("text", { x: x(i), y: H - 12, "text-anchor": "middle" }, labels[i]));
  }
  svg.append(grid);

  series.forEach((s, k) => {
    const colour = COLOURS[k % COLOURS.length];
    let d = "";
    let pen = false;
    s.values.forEach((v, i) => {
      if (!Number.isFinite(v)) {
        pen = false;
        return;
      }
      d += `${pen ? "L" : "M"}${x(i).toFixed(1)} ${y(v).toFixed(1)}`;
      pen = true;
    });
    svg.append(el("path", { d, class: "line", stroke: colour }));
    if (n <= 40) {
      s.values.forEach((v, i) => {
        if (Number.isFinite(v)) svg.append(el("circle", { cx: x(i), cy: y(v), r: 3, fill: colour }));
      });
    }
  });

  // The readout: the step nearest the pointer.
  const cursor = el("line", { class: "cursor", y1: T, y2: H - B, visibility: "hidden" });
  svg.append(cursor);
  const readout = document.createElement("p");
  readout.className = "readout";
  readout.textContent = " ";
  const show = (event) => {
    const rect = svg.getBoundingClientRect();
    const px = ((event.clientX - rect.left) / rect.width) * W;
    const i = n === 1 ? 0 : Math.max(0, Math.min(n - 1, Math.round(((px - L) / (W - L - R)) * (n - 1))));
    cursor.setAttribute("x1", x(i));
    cursor.setAttribute("x2", x(i));
    cursor.setAttribute("visibility", "visible");
    const values = series.map((s) => {
      const v = s.values[i];
      const text = Number.isFinite(v) ? number(v) : "missing";
      return series.length > 1 ? `${s.name} ${text}` : text;
    });
    readout.textContent = `${labels[i]}: ${values.join(" · ")}${units ? ` ${units}` : ""}`;
  };
  svg.addEventListener("pointermove", show);
  svg.addEventListener("pointerleave", () => {
    cursor.setAttribute("visibility", "hidden");
    readout.textContent = " ";
  });
  box.append(svg, readout);

  if (series.length > 1) {
    const legend = document.createElement("p");
    legend.className = "legend";
    series.forEach((s, k) => {
      const item = document.createElement("span");
      item.style.setProperty("--swatch", COLOURS[k % COLOURS.length]);
      item.textContent = s.name;
      legend.append(item);
    });
    box.append(legend);
  }
  return box;
}
