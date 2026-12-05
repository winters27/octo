// The parts of the dashboard that area 2's pages own: their eleven panes in index.html and their
// blocks of admin.js. A missing pane or block text throws an error naming it, so a test over
// these parts never passes by reading nothing.

export const AREA2_PANES = ['downloads', 'checks', 'soulseek', 'spotiflac', 'lidarr', 'imports', 'radio', 'search', 'mixes', 'lastfm', 'listenbrainz'];

// Each block runs from its first text up to its second (not included).
export const AREA2_JS_RANGES = [
  ['// AcoustID account (Download checks)', '// Settings: load -> populate forms -> save on submit'],
  ['const heartSourceMeta = {', '// ---- Genre mapping rules'],
  ['async function loadSonic() {', 'const upgradeOutcomes = {'],
  ["document.getElementById('lidarr-test-connection')", 'async function loadRawConfig('],
  ['let radioDiscoveryStations = [];', '// Notifications: send a test through every configured transport'],
  ['async function loadCharts(', 'function relativeTime(iso) {'],
  ['function renderSlskdOpen() {', 'const HEALTH_PAGE = 50;'],
];

// [{name, html}]: each pane from its `<section` tag up to the line that closes it.
export function area2PaneHtml(html) {
  return AREA2_PANES.map(name => {
    const open = new RegExp(`<section[^>]*data-pane="${name}"`).exec(html);
    if (!open) throw new Error(`index.html has no pane "${name}"`);
    const end = html.indexOf('\n      </section>', open.index);
    if (end < 0) throw new Error(`the pane "${name}" has no closing line`);
    return { name, html: html.slice(open.index, end) };
  });
}

// [{from, to, code}]: each block of admin.js.
export function area2JsRanges(js) {
  return AREA2_JS_RANGES.map(([from, to]) => {
    const start = js.indexOf(from);
    if (start < 0) throw new Error(`admin.js has no "${from}"`);
    const end = js.indexOf(to, start);
    if (end < 0) throw new Error(`admin.js has no "${to}" after "${from}"`);
    return { from, to, code: js.slice(start, end) };
  });
}
