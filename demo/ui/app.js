// The demo page: a file path in, or many files joined into one store, Zarr
// URLs out, with the store's metadata and gridlook, and means over time and
// area computed next to the data. Every request goes to this page's own
// origin, which is nginx (demo/nginx.conf.in); the URLs handed out use the
// public URL, if one is configured, so they also work for people who reach
// the demo differently.

import { chart } from "./chart.js";

const $ = (id) => document.getElementById(id);

// Requests from this page: relative to it, so the demo also works when a
// front proxy mounts it under a path.
const page = new URL(".", location.href);
const local = (path) => new URL(path.replace(/^\/+/, ""), page).href;

const config = await fetch(local("config.json"), { cache: "no-store" })
  .then((r) => (r.ok ? r.json() : {}))
  .catch(() => ({}));

// URLs for others: the public URL from demo/run.sh --public-url, else ours.
const base = (config.publicUrl || page.href).replace(/\/+$/, "");
const shared = (path) => `${base}/${path.replace(/^\/+/, "")}`;

// A file is addressed by its absolute path with a known extension replaced
// by ".zarr" (tas.nc -> tas.zarr); with `full`, the name is kept
// (tas.nc.zarr), for when the short form matches several files.
const EXTENSIONS = ["nc", "nc4", "netcdf", "cdf", "h5", "hdf5", "he5", "hdf", "grib2", "grb2", "grib", "grb", "json", "parq", "parquet"];
const storePath = (path, full) => {
  const m = path.match(/^(.*\/[^/]+)\.([^./]+)$/);
  return (!full && m && EXTENSIONS.includes(m[2].toLowerCase()) ? m[1] : path) + ".zarr";
};
const encodePath = (path) => path.split("/").map(encodeURIComponent).join("/");

class GatewayError extends Error {}

const REASONS = {
  403: "This path is not under a directory the gateway serves.",
  404: "No such file.",
  422: "The gateway cannot read this file as netCDF, HDF5 or GRIB.",
  502: "The gateway does not answer. Is it running?",
  504: "The gateway took too long to answer.",
};

async function failure(response, what) {
  const text = (await response.text().catch(() => "")).trim();
  const detail = text && !text.startsWith("<") ? text : "";
  const reason = REASONS[response.status] || `${what} failed (HTTP ${response.status}).`;
  return new GatewayError(detail && !reason.toLowerCase().includes(detail.toLowerCase()) ? `${reason} ${detail}` : reason);
}

const post = (path, body) =>
  fetch(local(path), { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });

// A signed link for a file (`{path}`) or an aggregate (`{aggregate}`);
// nginx adds the gateway's token.
async function signedLink(what) {
  const response = await post("api/links", what);
  if (response.status === 403) {
    const text = await response.text();
    if (text.includes("disabled")) {
      throw new GatewayError("This is not public, and the gateway does not hand out links (links.allow_public).");
    }
    throw new GatewayError(REASONS[403]);
  }
  if (!response.ok) throw await failure(response, "Creating a link");
  const made = await response.json();
  return { python: made.python, browser: made.browser, link: true, expires: made.expires_at };
}

// Gateway paths for one file: python and browser profile, and what kind of
// access they give.
async function resolve(path) {
  // Files under a public prefix have a plain URL that names the file.
  const direct = (profile, full) => `/z/-/${profile}${encodePath(storePath(path, full))}`;
  let full = false;
  let response = await fetch(local(direct("python", full)) + "/.zmetadata");
  if (response.status === 409) {
    full = true;
    response = await fetch(local(direct("python", full)) + "/.zmetadata");
  }
  if (response.ok) {
    return { python: direct("python", full), browser: direct("browser", full), link: false };
  }
  // 401: not public.
  if (response.status !== 401) throw await failure(response, "Opening the file");
  return signedLink({ path });
}

// Gateway paths for a joined store: plain if all its files are public,
// else a signed link.
async function resolveJoined(state) {
  const direct = (profile) => `/a/-/${profile}/${state.store}`;
  const response = await fetch(local(direct("python")) + "/.zmetadata");
  if (response.ok) return { python: direct("python"), browser: direct("browser"), link: false };
  if (response.status !== 401 && response.status !== 404) throw await failure(response, "Opening the joined store");
  return signedLink({ aggregate: state.id });
}

// Copy, also where the clipboard API is missing (plain http off localhost).
async function copy(text, button) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    const area = Object.assign(document.createElement("textarea"), { value: text });
    area.style.cssText = "position:fixed;opacity:0";
    document.body.append(area);
    area.select();
    const ok = document.execCommand("copy");
    area.remove();
    if (!ok) {
      prompt("Copy:", text);
      return;
    }
  }
  const label = button.textContent;
  button.textContent = "Copied";
  setTimeout(() => (button.textContent = label), 1200);
}

function status(text, isError = false) {
  $("status").textContent = text;
  $("status").classList.toggle("error", isError);
}

const formatExpiry = (seconds) =>
  new Date(seconds * 1000).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });

const formatTime = (ms) =>
  ms < 10 ? `${ms.toFixed(1)} ms` : ms < 2000 ? `${Math.round(ms)} ms` : `${(ms / 1000).toFixed(1)} s`;

// The metadata view from @freva-org/data-inspector, which demo/run.sh puts
// into demo/run/vendor; loaded on first use.
let inspector = null;
async function showMetadata(url) {
  const target = $("metadata");
  target.replaceChildren();
  try {
    inspector ??= await import(local("vendor/data-inspector.mjs"));
    target.innerHTML = await inspector.loadZarrMetadataHtml(url, { getAuthHeaders: () => ({}), mainColor: "#3aa9a5" });
  } catch (e) {
    target.textContent = `Cannot show the metadata: ${e.message}`;
  }
}

// gridlook over the whole window. Our own copy under /gridlook/, so the
// globe loads from this origin like everything else. The store's globe and
// the computed result's.
const globes = { store: null, computed: null };
let globeOpener = null;
function openGlobe(urls, opener) {
  const dialog = $("globe");
  globeOpener = opener;
  $("globe-title").textContent = urls.title;
  $("globe-open").href = urls.shared;
  $("globe-frame").src = urls.local;
  dialog.showModal();
}
// gridlook's URLs for a store's browser path.
const globeFor = (title, browser) => ({
  title,
  local: `${local("gridlook/")}#${local(browser)}`,
  shared: `${shared("gridlook/")}#${shared(browser)}`,
});
$("globe-close").addEventListener("click", () => $("globe").close());
$("globe").addEventListener("close", () => {
  $("globe-frame").src = "about:blank";
  globeOpener?.focus();
});
$("globe-full").addEventListener("click", () => {
  if (document.fullscreenElement) document.exitFullscreen();
  else $("globe").requestFullscreen?.().catch(() => {});
});
document.addEventListener("fullscreenchange", () => {
  $("globe-full").textContent = document.fullscreenElement ? "Exit full screen" : "Full screen";
});
$("visualise").addEventListener("click", () => openGlobe(globes.store, $("visualise")));
$("computed-visualise").addEventListener("click", () => openGlobe(globes.computed, $("computed-visualise")));

// Hide whatever the last request showed.
function reset() {
  $("result").hidden = true;
  $("progress").hidden = true;
  $("problems").hidden = true;
  $("joined").hidden = true;
  $("compute").hidden = true;
  $("computed").hidden = true;
  computing++;
  status("");
}

// How a store may be read, for the badge on a card.
const access = (store) =>
  store.link
    ? store.expires
      ? `Signed link until ${formatExpiry(store.expires)}`
      : "Signed link, never expires"
    : "Public, no token needed";

// The result card, the same for one file and a joined store.
async function showStore(store, { title, timing, joined }) {
  const python = shared(store.python);
  const browser = shared(store.browser);
  $("store-name").textContent = title;
  // File names in the code font, "9 files joined along time" in the text font.
  $("store-name").classList.toggle("plain", Boolean(joined));
  $("globe-title").classList.toggle("plain", Boolean(joined));
  $("access").textContent = access(store);
  $("timing").textContent = timing;
  $("url-python").textContent = python;
  $("url-browser").textContent = browser;
  $("snippet").textContent = `import xarray as xr\n\nds = xr.open_zarr(\n    "${python}",\n    consolidated=True,\n    zarr_format=2,\n)`;
  globes.store = globeFor(title, store.browser);
  $("globe-link").href = globes.store.shared;
  if (joined) showJoined(joined);
  status("");
  $("result").hidden = false;
  await showMetadata(local(store.python));
}

// What a joined store holds: dimensions, variables, notes.
function showJoined(state) {
  const dims = Object.entries(state.dims || {}).map(([d, n]) => `${d} ${n}`).join(" · ");
  const vars = state.variables || [];
  const named = vars.length > 8 ? `${vars.slice(0, 8).join(", ")} and ${vars.length - 8} more` : vars.join(", ");
  $("joined-dims").textContent = `${dims}; ${vars.length} variable${vars.length === 1 ? "" : "s"}: ${named}`;
  const notes = state.warnings || [];
  $("joined-notes").hidden = !notes.length;
  if (notes.length) {
    $("joined-notes").querySelector("summary").textContent =
      `${notes.length} note${notes.length === 1 ? "" : "s"} on what was left out`;
    $("joined-notes").querySelector("ul").replaceChildren(
      ...notes.map((n) => Object.assign(document.createElement("li"), { textContent: n })),
    );
  }
  $("joined").hidden = false;
}

let current = 0;
async function open(path) {
  path = path.trim().replace(/(.)\/+$/, "$1");
  const ticket = ++current;
  reset();
  if (!path) return;
  if (!path.startsWith("/")) return status("Enter an absolute path, starting with /.", true);

  remember(path);

  status("Opening…");
  $("go").disabled = true;
  const started = performance.now();
  let store;
  try {
    store = await resolve(path);
  } catch (e) {
    if (ticket === current) status(e instanceof GatewayError ? e.message : `Request failed: ${e.message}`, true);
    return;
  } finally {
    $("go").disabled = false;
  }
  if (ticket !== current) return;
  // What it offers for computing comes while the metadata loads.
  fetch(local(`api/computed/offer?path=${encodeURIComponent(path)}`))
    .then((r) => (r.ok ? r.json() : null))
    .catch(() => null)
    .then((offered) => {
      if (ticket === current) showCompute({ path }, offered);
    });
  await showStore(store, {
    title: decodeURIComponent(store.python.split("/").pop()),
    timing: `opened in ${formatTime(performance.now() - started)}`,
  });
}

// Several files: added one by one (or pasted several lines at once), shown
// as a list, joined on request.

// Patterns have wildcards or braces; a leading "!" excludes what one matches.
const isExclusion = (line) => line.startsWith("!");
const isPattern = (line) => /[*?[{]/.test(line) || isExclusion(line);
// Absolute, after the "!" of an exclusion.
const isAbsolute = (line) => line.replace(/^!/, "").startsWith("/");
const plural = (n, word) => `${n} ${word}${n === 1 ? "" : "s"}`;
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
let items = [];

// The address keeps the list (`join=`, repeated) and the inspected file
// (`path=`), so a reload or a bookmark brings them back.
function remember(path) {
  const here = new URL(location.href);
  here.searchParams.delete("join");
  for (const item of items) here.searchParams.append("join", item);
  if (path) here.searchParams.set("path", path);
  here.hash = "";
  history.replaceState(null, "", here);
}

function renderItems() {
  const exclusions = items.filter(isExclusion).length;
  const patterns = items.filter(isPattern).length - exclusions;
  const files = items.length - patterns - exclusions;
  const joined = [files && plural(files, "file"), patterns && plural(patterns, "pattern")].filter(Boolean).join(" and ");
  let total = "";
  if (previewed) {
    total = ` · ${plural(previewed.files, "file")}`;
    if (previewed.files > previewed.max_files) total += `, more than the ${previewed.max_files} this gateway joins`;
  }
  $("join-count").textContent =
    `To join: ${joined || "nothing yet"}` + (exclusions ? `, minus ${plural(exclusions, "exclusion")}` : "") + total;
  $("join-list").replaceChildren(
    ...items.map((item) => {
      const row = document.createElement("li");
      const remove = Object.assign(document.createElement("button"), {
        type: "button",
        textContent: "✕",
        title: "Remove",
        className: "remove",
      });
      remove.setAttribute("aria-label", `Remove ${item}`);
      remove.addEventListener("click", () => {
        items = items.filter((i) => i !== item);
        renderItems();
        remember();
      });
      // The whole path, wrapped after slashes where it is too long.
      const path = document.createElement("code");
      for (const [i, part] of item.split("/").entries()) {
        if (i) path.append("/", document.createElement("wbr"));
        path.append(part);
      }
      row.append(path);
      row.classList.toggle("excluded", isExclusion(item));
      const kind = isExclusion(item) ? "excluded" : isPattern(item) ? "pattern" : "";
      if (kind) row.append(Object.assign(document.createElement("small"), { textContent: kind }));
      const seen = preview.get(item);
      if (seen) row.append(Object.assign(document.createElement("span"), { className: "count", textContent: countOf(seen) }));
      // Copy, e.g. to paste into the field above and change a little.
      const copier = Object.assign(document.createElement("button"), {
        type: "button",
        textContent: "Copy",
        title: "Copy this path, e.g. to paste it into the field above and change it",
        className: "copy",
      });
      copier.setAttribute("aria-label", `Copy ${item}`);
      copier.addEventListener("click", () => copy(item, copier));
      row.append(copier, remove);
      if (seen?.problems?.length) {
        const why = seen.problems.map((p) => (p.file === item ? p.reason : `${p.file}: ${p.reason}`));
        row.append(Object.assign(document.createElement("p"), { className: "row-problem", textContent: why.join("; ") }));
      }
      if (seen?.groups || seen?.names) row.append(names(item, seen));
      return row;
    }),
  );
  $("joining").hidden = !items.length;
  suggestDims();
  askPreview();
}

// What the entries match, from the gateway (api/patterns), by entry: counts,
// problems, and per pattern its files by the name its first * matched.
let preview = new Map();
let previewed = null;
let previewAsked = "";
let previewTimer = 0;
function askPreview() {
  const body = JSON.stringify({ files: items.filter((l) => !isPattern(l)), patterns: items.filter(isPattern) });
  if (body === previewAsked) return;
  clearTimeout(previewTimer);
  previewTimer = setTimeout(async () => {
    previewAsked = body;
    let answer = null;
    if (items.length) {
      try {
        const response = await fetch(local("api/patterns"), {
          method: "POST",
          headers: { "content-type": "application/json" },
          body,
        });
        if (response.ok) answer = await response.json();
      } catch {
        // No counts then; joining still says what is wrong.
      }
    }
    if (body !== previewAsked) return;
    preview = new Map((answer?.entries ?? []).map((e) => [e.entry, e]));
    previewed = answer;
    renderItems();
  }, 300);
}

function countOf(seen) {
  if (seen.kind === "exclusion") return `−${plural(seen.files, "file")}`;
  if (seen.excluded) return `${seen.files - seen.excluded} of ${plural(seen.files, "file")}`;
  return plural(seen.files, "file");
}

// The exclusion that leaves out one name a pattern's first * matched:
// the pattern with that component replaced by the name.
function exclusionFor(pattern, name) {
  const parts = pattern.split("/");
  const level = parts.findIndex((p) => /[*?[{]/.test(p));
  if (level < 0) return null;
  parts[level] = name.replace(/[[*?]/g, (c) => `[${c}]`);
  return "!" + parts.join("/");
}

// Patterns whose folded list of names is open, and what their filters hold,
// so that a new answer from the gateway keeps them as they were.
const opened = new Set();
const filters = new Map();
// More names than this are folded away, with a filter.
const FOLD = 30;

// What a pattern's first * matched: a few names as buttons; many folded
// under "Choose among N", with a filter; too many only counted.
function names(pattern, seen) {
  const parts = pattern.split("/");
  const level = parts.findIndex((p) => /[*?[{]/.test(p));
  const what = level >= 0 && level < parts.length - 1 ? "directories" : "names";
  if (!seen.groups) {
    return Object.assign(document.createElement("p"), {
      className: "row-note",
      textContent: `${seen.names} ${what} at the first *: too many to list`,
    });
  }
  const list = chips(pattern, seen.groups);
  if (seen.groups.length <= FOLD) return list;
  const fold = Object.assign(document.createElement("details"), { className: "names" });
  fold.open = opened.has(pattern);
  fold.addEventListener("toggle", () => (fold.open ? opened.add(pattern) : opened.delete(pattern)));
  const out = seen.groups.filter((g) => g.excluded === g.files).length;
  const summary = document.createElement("summary");
  summary.textContent = `Choose among ${seen.groups.length} ${what}` + (out ? ` (${out} left out)` : "");
  const filter = Object.assign(document.createElement("input"), {
    type: "search",
    placeholder: "Filter, e.g. cl",
    value: filters.get(pattern) ?? "",
  });
  filter.setAttribute("aria-label", `Filter the ${what}`);
  const apply = () => {
    filters.set(pattern, filter.value);
    const text = filter.value.trim().toLowerCase();
    for (const chip of list.children) chip.hidden = Boolean(text) && !chip.dataset.name.toLowerCase().includes(text);
  };
  filter.addEventListener("input", apply);
  // Enter in the filter neither joins nor adds anything.
  filter.addEventListener("keydown", (event) => {
    if (event.key === "Enter") event.preventDefault();
  });
  apply();
  fold.append(summary, filter, list);
  return fold;
}

// A pattern's names as buttons: click one to leave it out, again to put it back.
function chips(pattern, groups) {
  const box = Object.assign(document.createElement("div"), { className: "chips" });
  for (const group of groups) {
    const kept = group.files - group.excluded;
    const chip = Object.assign(document.createElement("button"), {
      type: "button",
      textContent: `${group.name} ${group.excluded && kept ? `${kept}/${group.files}` : group.files}`,
    });
    chip.dataset.name = group.name;
    if (group.excluded === group.files) chip.classList.add("off");
    else if (group.excluded) chip.classList.add("partial");
    chip.title = !group.excluded
      ? `Leave out ${group.name} (${plural(group.files, "file")})`
      : `Left out by ${group.excluded_by.join(", ")}`;
    chip.addEventListener("click", () => toggle(pattern, group));
    box.append(chip);
  }
  return box;
}

function toggle(pattern, group) {
  const exclusion = exclusionFor(pattern, group.name);
  if (!exclusion) return;
  if (!group.excluded) {
    if (!items.includes(exclusion)) items.push(exclusion);
  } else if (group.excluded === group.files && group.excluded_by.length === 1 && group.excluded_by[0] === exclusion) {
    items = items.filter((i) => i !== exclusion);
  } else {
    const which = group.excluded_by.join(", ");
    status(`${group.excluded} of ${plural(group.files, "file")} of ${group.name} are left out by ${which}; remove ${group.excluded_by.length > 1 ? "those entries" : "that entry"} to put them back.`);
    return;
  }
  status("");
  renderItems();
  remember();
}

// Add what the field holds (one or more lines); false if it was not added.
function add(text) {
  const lines = text.split(/\r?\n/).map((l) => l.trim().replace(/(.)\/+$/, "$1")).filter(Boolean);
  if (!lines.length) return false;
  const relative = lines.find((l) => !isAbsolute(l));
  if (relative) {
    status(`Enter an absolute path, starting with / (or !/ to leave files out): ${relative}`, true);
    return false;
  }
  for (const line of lines) if (!items.includes(line)) items.push(line);
  status("");
  renderItems();
  remember();
  $("path").value = "";
  updateField();
  $("path").focus();
  return true;
}

// A pattern cannot be inspected on its own: Enter adds it instead.
function updateField() {
  $("go").disabled = isPattern($("path").value);
}

// "Join along" suggests the dimensions of the first file in the list.
let dimsOf = null;
async function suggestDims() {
  const first = items.find((l) => !isPattern(l));
  if (!first || first === dimsOf) return;
  dimsOf = first;
  try {
    const store = await resolve(first);
    const meta = await fetch(local(store.python) + "/.zmetadata").then((r) => r.json());
    const dims = new Set(["time"]);
    for (const [key, doc] of Object.entries(meta.metadata || {})) {
      if (key.endsWith("/.zattrs")) for (const d of doc._ARRAY_DIMENSIONS || []) dims.add(d);
    }
    if (dimsOf !== first) return;
    $("dims").replaceChildren(...[...dims].map((d) => Object.assign(document.createElement("option"), { value: d })));
  } catch {
    // Only suggestions; the gateway checks the dimension when joining.
  }
}

function progress(read, total) {
  $("bar").style.width = `${total ? (100 * read) / total : 0}%`;
  $("progress-text").textContent = read
    ? `Reading headers: ${read} of ${plural(total, "file")}`
    : `${plural(total, "file")} to read; waiting for a free slot…`;
  $("progress").hidden = false;
}

// The directory all `paths` share, to show them shorter.
function commonDir(paths) {
  const parts = paths.map((p) => p.split("/").slice(0, -1));
  if (!parts.length) return "";
  let n = 0;
  while (parts.every((p) => n < p.length && p[n] === parts[0][n])) n++;
  return n > 1 ? `${parts[0].slice(0, n).join("/")}/` : "";
}

// Every problem the gateway reported, one row each.
/// `more`: problems the gateway found but left out of `errors`.
function showProblems(title, errors, more = 0) {
  const files = errors.map((e) => e.file).filter(Boolean);
  const dir = commonDir([...files, ...items]);
  const short = (text) => (dir ? text.split(dir).join("") : text);
  $("problems-title").textContent = title;
  $("problems-base").replaceChildren();
  if (dir) $("problems-base").append("Paths below are relative to ", Object.assign(document.createElement("code"), { textContent: dir }));
  $("problems-rows").replaceChildren(
    ...errors.map((e) => {
      const row = document.createElement("tr");
      row.append(
        Object.assign(document.createElement("td"), { textContent: e.file ? short(e.file) : "all files" }),
        Object.assign(document.createElement("td"), { textContent: short(e.reason) }),
      );
      return row;
    }),
  );
  $("problems-more").hidden = !more;
  $("problems-more").textContent = more
    ? `And ${plural(more, "more problem")} the gateway did not list. Fixing the ones above often fixes them too.`
    : "";
  $("problems").hidden = false;
  status("");
}

/// "3 of 2016 files cannot be joined along time", counting the files named.
function failedTitle(errors, more, total, concat) {
  const named = new Set(errors.map((e) => e.file).filter(Boolean)).size;
  if (!named) return `${plural(total, "file")} cannot be joined along ${concat}`;
  const lead = more && named < total ? "At least " : "";
  return `${lead}${named} of ${plural(total, "file")} cannot be joined along ${concat}`;
}

const REFUSED = {
  400: "Some files or patterns are not there",
  403: "Some files or patterns are outside the directories the gateway serves",
};

async function join() {
  const ticket = ++current;
  reset();
  if (!items.length) return;
  const concat = $("concat").value.trim() || "time";

  status("Asking the gateway…");
  $("join-go").disabled = true;
  const started = performance.now();
  try {
    let response = await post("api/aggregates", {
      files: items.filter((l) => !isPattern(l)),
      patterns: items.filter(isPattern),
      concat_dim: concat,
    });
    if (!response.ok) {
      const body = await response.clone().json().catch(() => null);
      if (body?.errors?.length) return showProblems(REFUSED[response.status] || body.error, body.errors, body.more_errors);
      if (response.status === 413) return status(`Too many files: ${body?.error ?? ""}`, true);
      if (response.status === 501) return status("This gateway does not join files: its config has no [aggregates] directory.", true);
      throw await failure(response, "Joining");
    }
    let state = await response.json();
    status("");
    while (state.status === "building") {
      progress(state.files_read, state.files);
      await sleep(700);
      if (ticket !== current) return;
      response = await fetch(local(state.status_url));
      if (!response.ok) throw await failure(response, "Asking how the join is going");
      state = await response.json();
    }
    $("progress").hidden = true;
    if (ticket !== current) return;
    if (state.status === "failed") {
      return showProblems(failedTitle(state.errors, state.more_errors, state.files, concat), state.errors, state.more_errors);
    }
    const store = await resolveJoined(state);
    if (ticket !== current) return;
    showCompute({ aggregate: state.id }, state.compute);
    await showStore(store, {
      title: `${plural(state.files, "file")} joined along ${concat}`,
      timing: `ready in ${formatTime(performance.now() - started)}`,
      joined: state,
    });
  } catch (e) {
    $("progress").hidden = true;
    if (ticket === current) status(e instanceof GatewayError ? e.message : `Request failed: ${e.message}`, true);
  } finally {
    $("join-go").disabled = false;
  }
}

// Compute: means over time and area of the store shown, as the gateway
// offers them (api/computed/offer, or `compute` in a join's status).

let computeFrom = null;
let offer = null;
let chosen = new Set();
let computing = 0;
// The shortest period worth offering for data with steps this long.
const PERIODS = { all: Infinity, year: 365 * 86400, season: 89 * 86400, month: 28 * 86400, day: 86400 };

function showCompute(from, offered) {
  computeFrom = from;
  offer = offered;
  const vars = offered?.variables ?? [];
  $("compute").hidden = !vars.length;
  $("computed").hidden = true;
  $("compute-problems").hidden = true;
  $("compute-progress").hidden = true;
  if (!vars.length) return;
  chosen = new Set([(vars.find((v) => v.time) ?? vars[0]).name]);
  const time = offered.time;
  $("over-time").disabled = !time;
  $("over-time").checked = Boolean(time);
  $("over-area").checked = !time;
  $("range-row").hidden = !time;
  $("range-from").value = time ? time.first.split(" ")[0] : "";
  $("range-to").value = time ? time.last.split(" ")[0] : "";
  // No period shorter than (or as long as) the data's own steps.
  const step = time?.step_seconds ?? 0;
  for (const option of $("per").options) {
    option.hidden = option.disabled = step > 0 && PERIODS[option.value] <= step * 1.5;
  }
  if ($("per").selectedOptions[0]?.disabled) $("per").value = "all";
  renderComputeVars();
  updateCompute();
}

function renderComputeVars() {
  $("compute-vars").replaceChildren(
    ...offer.variables.map((v) => {
      const chip = Object.assign(document.createElement("button"), { type: "button", textContent: v.name });
      chip.classList.toggle("on", chosen.has(v.name));
      chip.setAttribute("aria-pressed", chosen.has(v.name));
      chip.title = `${v.name}(${v.dims.join(", ")})`;
      chip.addEventListener("click", () => {
        if (chosen.has(v.name) && chosen.size > 1) chosen.delete(v.name);
        else chosen.add(v.name);
        renderComputeVars();
        updateCompute();
      });
      return chip;
    }),
  );
}

// The variables chosen, and what is asked of them.
function computeChoice() {
  const vars = offer.variables.filter((v) => chosen.has(v.name));
  const time = $("over-time").checked && !$("over-time").disabled;
  const area = $("over-area").checked && !$("over-area").disabled;
  const per = time ? $("per").value : null;
  const climatology = time && $("climatology").checked && !$("climatology").disabled;
  const from = $("range-from").value.trim();
  const to = $("range-to").value.trim();
  return { vars, time, area, per, climatology, from, to };
}

function updateCompute() {
  if (!offer) return;
  const { vars } = computeChoice();
  const without = vars.find((v) => !v.area);
  $("over-area").disabled = Boolean(without);
  if (without) $("over-area").checked = false;
  $("area-label").classList.toggle("off", Boolean(without));
  $("area-note").textContent = without
    ? `Not for ${without.name}: ${without.area_problem}`
    : $("over-area").checked
      ? vars[0]?.area ?? ""
      : "";
  const timeless = vars.find((v) => !v.time);
  $("over-time").disabled = !offer.time || Boolean(timeless);
  if ($("over-time").disabled) $("over-time").checked = false;
  $("time-row").hidden = !$("over-time").checked;
  const per = $("per").value;
  const climatology = per === "month" || per === "season";
  $("climatology").disabled = !climatology;
  if (!climatology) $("climatology").checked = false;
  $("climatology-label").classList.toggle("off", !climatology);
  const choice = computeChoice();
  $("compute-go").disabled = !(choice.time || choice.area);
  $("compute-like").replaceChildren(...likeText(choice));
  $("compute-cost").textContent = costText(choice);
}

for (const id of ["over-time", "over-area", "per", "climatology", "range-from", "range-to"]) {
  $(id).addEventListener("input", updateCompute);
  $(id).addEventListener("change", updateCompute);
}

// "1991", "1991-06", "1991-06-15" as [start, end) in ms (standard
// calendar: good enough for estimates and for CDO's seldate).
function period(text) {
  const m = text.match(/^(-?\d{1,4})(?:-(\d{1,2}))?(?:-(\d{1,2}))?/);
  if (!m) return null;
  const [y, mo, d] = [Number(m[1]), m[2] ? Number(m[2]) : null, m[3] ? Number(m[3]) : null];
  const start = Date.UTC(y, (mo ?? 1) - 1, d ?? 1);
  const end = d ? Date.UTC(y, mo - 1, d + 1) : mo ? Date.UTC(y, mo, 1) : Date.UTC(y + 1, 0, 1);
  return [start, end];
}
const isoDay = (ms) => new Date(ms).toISOString().slice(0, 10);

// About how many steps the range holds.
function stepsIn({ from, to }) {
  const time = offer.time;
  if (!time) return 1;
  const all = [period(time.first), period(time.last)];
  if (!all[0] || !all[1]) return time.steps;
  const [lo, hi] = [all[0][0], all[1][1]];
  const a = from ? period(from)?.[0] ?? lo : lo;
  const b = to ? period(to)?.[1] ?? hi : hi;
  const share = Math.max(0, Math.min(hi, b) - Math.max(lo, a)) / (hi - lo || 1);
  return Math.round(time.steps * Math.min(1, share));
}

function bytes(n) {
  const units = ["bytes", "kB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1000 && i < units.length - 1) {
    n /= 1000;
    i++;
  }
  return `${n < 10 && i ? n.toFixed(1) : Math.round(n)} ${units[i]}`;
}

function costText(choice) {
  if (!choice.vars.length) return "";
  const steps = stepsIn(choice);
  if (offer.time && !steps) return "The range lies outside the data.";
  const total = choice.vars.reduce((sum, v) => sum + v.step_bytes * (v.time ? steps : 1), 0);
  return offer.time ? `Reads about ${plural(steps, "step")}, ${bytes(total)}` : `Reads ${bytes(total)}`;
}

// The same in CDO and in xarray, to show what is computed.
function likeText({ vars, area, per, climatology, from, to }) {
  if (!vars.length || (!per && !area)) return [];
  const monthly = (offer.time?.step_seconds ?? 0) > 20 * 86400;
  const t = offer.time?.dim ?? "time";
  const ops = [];
  if (per) {
    ops.push({
      all: "-timmean",
      year: monthly ? "-yearmonmean" : "-yearmean",
      season: climatology ? "-yseasmean" : "-seasmean",
      month: climatology ? "-ymonmean" : "-monmean",
      day: "-daymean",
    }[per]);
  }
  if (area) ops.push("-fldmean");
  const full = offer.time && from === offer.time.first.split(" ")[0] && to === offer.time.last.split(" ")[0];
  const range = offer.time && !full && (from || to);
  if (range) {
    const a = from ? period(from) : null;
    const b = to ? period(to) : null;
    ops.push(`-seldate,${a ? isoDay(a[0]) : "0001-01-01"},${b ? isoDay(b[1] - 86400000) : "9999-12-31"}`);
  }
  ops.push(`-selname,${vars.map((v) => v.name).join(",")}`);
  let xr = vars.length === 1 ? `ds["${vars[0].name}"]` : `ds[[${vars.map((v) => `"${v.name}"`).join(", ")}]]`;
  if (range) xr += `.sel(${t}=slice(${from ? `"${from}"` : "None"}, ${to ? `"${to}"` : "None"}))`;
  if (area) {
    const v = vars[0];
    const n = /HEALPix/.test(v.area ?? "") ? 1 : 2;
    const dims = v.dims.slice(-n).map((d) => `"${d}"`).join(", ");
    xr += `.weighted(area).mean(${n === 1 ? dims : `(${dims})`})`;
  }
  if (per) {
    xr += {
      all: `.mean("${t}")`,
      year: `.resample(${t}="YS").mean()`,
      season: climatology ? `.groupby("${t}.season").mean()` : `.resample(${t}="QS-DEC").mean()`,
      month: climatology ? `.groupby("${t}.month").mean()` : `.resample(${t}="MS").mean()`,
      day: `.resample(${t}="D").mean()`,
    }[per];
  }
  const code = (text) => Object.assign(document.createElement("code"), { textContent: text });
  const out = ["Like ", code(`cdo ${ops.join(" ")} in.nc out.nc`), " or ", code(xr)];
  if (per && per !== "day") out.push(", with each step weighted by its length from the time bounds");
  return out;
}

function showComputeProblems(reasons) {
  $("compute-progress").hidden = true;
  const box = $("compute-problems");
  const sentence = (r) => r.charAt(0).toUpperCase() + r.slice(1);
  box.replaceChildren(
    ...reasons.map((r) => Object.assign(document.createElement("p"), { textContent: sentence(r) })),
  );
  box.hidden = false;
}

function computeProgress(read, total) {
  $("compute-bar").style.width = `${total ? (100 * read) / total : 0}%`;
  $("compute-progress-text").textContent = read
    ? `Reading ${read} of ${plural(total, "step")}`
    : `${plural(total, "step")} to read; waiting for a free slot…`;
  $("compute-progress").hidden = false;
}

async function runCompute() {
  const ticket = ++computing;
  const choice = computeChoice();
  $("compute-problems").hidden = true;
  $("computed").hidden = true;
  const body = { ...computeFrom, variables: choice.vars.map((v) => v.name), area: choice.area };
  if (choice.per) {
    body.time = choice.per;
    body.climatology = choice.climatology;
  }
  if (offer.time && (choice.from || choice.to)) body.range = [choice.from || null, choice.to || null];
  $("compute-go").disabled = true;
  const started = performance.now();
  try {
    let response = await post("api/computed", body);
    if (!response.ok) {
      const answer = await response.clone().json().catch(() => null);
      if (answer?.errors?.length) return showComputeProblems(answer.errors.map((e) => e.reason));
      if (response.status === 501) return showComputeProblems(["This gateway does not compute: its config has no [aggregates] directory."]);
      const text = (await response.text().catch(() => "")).trim();
      return showComputeProblems([text || `Computing failed (HTTP ${response.status}).`]);
    }
    let state = await response.json();
    while (state.status === "computing") {
      computeProgress(state.steps_read, state.steps);
      await sleep(500);
      if (ticket !== computing) return;
      response = await fetch(local(state.status_url));
      if (!response.ok) throw await failure(response, "Asking how the computation is going");
      state = await response.json();
    }
    $("compute-progress").hidden = true;
    if (ticket !== computing) return;
    if (state.status === "failed") return showComputeProblems(state.errors.map((e) => e.reason));
    await showComputed(state, body, `ready in ${formatTime(performance.now() - started)}`, ticket);
  } catch (e) {
    if (ticket === computing) showComputeProblems([e.message]);
  } finally {
    $("compute-go").disabled = false;
  }
}

$("compute-form").addEventListener("submit", (event) => {
  event.preventDefault();
  runCompute();
});

// The result: a store of its own. Maps go to gridlook, series get a chart.
let csv = null;
async function showComputed(state, body, timing, ticket) {
  const store = await resolveJoined(state);
  if (ticket !== computing) return;
  const title = state.description.charAt(0).toUpperCase() + state.description.slice(1);
  $("computed-title").textContent = title;
  $("computed-access").textContent = access(store);
  $("computed-timing").textContent = timing;
  const python = shared(store.python);
  $("computed-python").textContent = python;
  $("computed-browser").textContent = shared(store.browser);
  $("computed-snippet").textContent = `import xarray as xr\n\nds = xr.open_zarr(\n    "${python}",\n    consolidated=True,\n    zarr_format=2,\n)`;
  globes.computed = globeFor(title, store.browser);
  $("computed-globe").href = globes.computed.shared;
  const notes = state.warnings || [];
  $("computed-notes").hidden = !notes.length;
  if (notes.length) {
    $("computed-notes").querySelector("summary").textContent = plural(notes.length, "note");
    $("computed-notes").querySelector("ul").replaceChildren(
      ...notes.map((n) => Object.assign(document.createElement("li"), { textContent: n })),
    );
  }
  const series = body.area;
  $("computed-visualise").hidden = series;
  $("computed-globe").hidden = series;
  $("computed-csv").hidden = true;
  $("charts").replaceChildren();
  $("computed").hidden = false;
  $("computed").scrollIntoView({ behavior: "smooth", block: "nearest" });
  if (series) await drawCharts(store, state, ticket);
}

// Read a whole (small) array of the computed store through the browser
// profile: zlib chunks, little-endian floats.
async function readArray(base, meta, name) {
  const zarray = meta[`${name}/.zarray`];
  const dims = meta[`${name}/.zattrs`]?._ARRAY_DIMENSIONS ?? [];
  const { shape, chunks, dtype, compressor } = zarray;
  const typed = { "<f4": Float32Array, "<f8": Float64Array, "<i4": Int32Array, "<i8": BigInt64Array }[dtype];
  if (!typed) throw new Error(`${name}: type ${dtype} cannot be charted`);
  const rest = shape.slice(1).reduce((a, b) => a * b, 1);
  const rows = shape.length ? shape[0] : 1;
  const out = new Float64Array(rows * rest);
  const count = shape.length ? Math.ceil(shape[0] / chunks[0]) : 1;
  for (let i = 0; i < count; i++) {
    const key = shape.length ? [i, ...shape.slice(1).map(() => 0)].join(".") : "0";
    const response = await fetch(`${base}/${name}/${key}`);
    if (response.status === 404) continue;
    if (!response.ok) throw await failure(response, `Reading ${name}`);
    let raw = await response.blob();
    if (compressor?.id === "zlib") raw = await new Response(raw.stream().pipeThrough(new DecompressionStream("deflate"))).blob();
    const values = new typed(await raw.arrayBuffer());
    const offset = shape.length ? i * chunks[0] * rest : 0;
    for (let j = 0; j < values.length && offset + j < out.length; j++) out[offset + j] = Number(values[j]);
  }
  return { values: out, shape, dims, attrs: meta[`${name}/.zattrs`] ?? {} };
}

async function drawCharts(store, state, ticket) {
  const base = local(store.browser);
  try {
    const meta = (await fetch(`${base}/.zmetadata`).then((r) => r.json())).metadata;
    const labels = state.labels?.length
      ? state.labels
      : (state.dates ?? []).map((d) => (d.endsWith(" 00:00:00") || / 12:00:00$/.test(d) ? d.split(" ")[0] : d));
    const columns = [];
    for (const name of state.variables ?? []) {
      const a = await readArray(base, meta, name);
      if (ticket !== computing) return;
      const units = a.attrs.units ?? "";
      const title = a.attrs.long_name ?? a.attrs.standard_name ?? name;
      if (a.shape.length === 0 || !labels.length) {
        const value = a.values[0];
        $("charts").append(Object.assign(document.createElement("p"), {
          className: "scalar",
          textContent: `${name}: ${Number.isFinite(value) ? value.toPrecision(6) : "missing"} ${units}`,
        }));
        continue;
      }
      if (a.shape.length > 2) continue;
      // Along a second dimension (levels, members): one line each, at most 8.
      const lines = [];
      const width = a.shape[1] ?? 1;
      let along = null;
      if (a.shape.length === 2 && meta[`${a.dims[1]}/.zarray`]) along = await readArray(base, meta, a.dims[1]);
      for (let k = 0; k < Math.min(width, 8); k++) {
        const values = Array.from({ length: a.shape[0] }, (_, i) => a.values[i * width + k]);
        const label = a.shape.length === 2 ? `${a.dims[1]} ${along ? along.values[k] : k}` : name;
        lines.push({ name: label, values });
        columns.push({ name: a.shape.length === 2 ? `${name} ${label}` : name, values });
      }
      $("charts").append(chart({ title, units, labels, series: lines }));
    }
    csv = columns.length
      ? ["date," + columns.map((c) => c.name).join(","),
         ...labels.map((l, i) => [l, ...columns.map((c) => (Number.isFinite(c.values[i]) ? c.values[i] : ""))].join(","))].join("\n")
      : null;
    $("computed-csv").hidden = !csv;
    $("computed-csv").dataset.name = `${state.id}.csv`;
  } catch (e) {
    $("charts").append(Object.assign(document.createElement("p"), { className: "hint", textContent: `Cannot draw the chart: ${e.message}` }));
  }
}

$("computed-csv").addEventListener("click", () => {
  if (!csv) return;
  const url = URL.createObjectURL(new Blob([csv], { type: "text/csv" }));
  const a = Object.assign(document.createElement("a"), { href: url, download: $("computed-csv").dataset.name });
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
});

for (const button of document.querySelectorAll("[data-copy]")) {
  button.addEventListener("click", () => copy($(button.dataset.copy).textContent, button));
}

// Enter inspects a file and adds a pattern.
$("open").addEventListener("submit", (event) => {
  event.preventDefault();
  const value = $("path").value;
  if (isPattern(value)) add(value);
  else open(value);
});
$("add").addEventListener("click", () => {
  if (!add($("path").value)) $("path").focus();
});
$("exclude").addEventListener("click", () => {
  const lines = $("path").value.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
  if (!add(lines.map((l) => (isExclusion(l) ? l : `!${l}`)).join("\n"))) $("path").focus();
});
$("path").addEventListener("input", updateField);
// With Inspect off, the browser no longer submits on Enter: add directly.
$("path").addEventListener("keydown", (event) => {
  if (event.key === "Enter" && isPattern($("path").value)) {
    event.preventDefault();
    add($("path").value);
  }
});
// Several lines pasted at once (from ls, find, a search) are added as they are.
$("path").addEventListener("paste", (event) => {
  const text = event.clipboardData?.getData("text") ?? "";
  if (/\n./.test(text.trim())) {
    event.preventDefault();
    add(text);
  }
});
$("join").addEventListener("submit", (event) => {
  event.preventDefault();
  join();
});
$("clear").addEventListener("click", () => {
  items = [];
  renderItems();
  remember();
  $("path").focus();
});

// Shortcuts: the directories the demo serves; a click starts the path.
if (config.dirs?.length) {
  const dirs = $("dirs");
  dirs.append(Object.assign(document.createElement("span"), { textContent: "Served:" }));
  const isPublic = (dir) => (config.public || []).some((p) => dir === p || dir.startsWith(`${p}/`));
  for (const dir of [...config.dirs, ...(config.public || []).filter((p) => !config.dirs.includes(p))]) {
    const button = Object.assign(document.createElement("button"), { type: "button", textContent: dir });
    if (isPublic(dir)) button.append(Object.assign(document.createElement("small"), { textContent: "public" }));
    button.addEventListener("click", () => {
      $("path").value = `${dir.replace(/\/+$/, "")}/`;
      updateField();
      $("path").focus();
    });
    dirs.append(button);
  }
  dirs.hidden = false;
}

$("theme").addEventListener("click", () => {
  const theme = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
  document.documentElement.dataset.theme = theme;
  try {
    localStorage.setItem("zg-demo-theme", theme);
  } catch {}
});

const params = new URLSearchParams(location.search);
items = [...new Set(params.getAll("join").filter(isAbsolute))];
renderItems();
const initial = params.get("path");
if (initial) {
  $("path").value = initial;
  updateField();
  open(initial);
} else {
  $("path").focus();
}
