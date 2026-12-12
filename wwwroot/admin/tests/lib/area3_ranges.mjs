// The parts of admin.js that hold the code of the Your library and System pages, each from a start
// text to an end text, for the area tests that read their words and their error shapes.

export const AREA3_JS_RANGES = [
  { name: 'genres', from: '// ---- Genre mapping rules', to: '// ---- File layout' },
  { name: 'tidy, explicit, covers, library actions and checks', from: 'let lastTidyRun = null;', to: 'async function loadSonic() {' },
  { name: 'weekly upgrade', from: 'const upgradeOutcomes = {', to: "document.getElementById('lidarr-test-connection')" },
  { name: 'settings file', from: 'async function loadRawConfig(', to: '// Restart button' },
  { name: 'try it on a song', from: '// "Try it on a song": the whole identification on a library file or on a name, never written.', to: 'async function parityFetch(' },
  { name: 'recently removed', from: '// ── Recently removed', to: 'async function loadCharts(' },
  { name: 'better quality', from: 'const lossy = {', to: 'function renderNotes(markdown) {' },
  { name: 'updates', from: 'function renderNotes(markdown) {', to: 'function renderSlskdOpen() {' },
  { name: 'library health', from: 'const HEALTH_PAGE = 50;', to: 'let familySupport = null;' },
  { name: 'page views', from: '\n// ── Page views\n', to: '\n// ── end Page views\n' },
];

// Each range's text, from its start text up to its end text. Throws, naming the range, when either
// text is missing.
export function area3Slices(source) {
  const text = source.replace(/\r\n/g, '\n');
  return AREA3_JS_RANGES.map(range => {
    const start = text.indexOf(range.from);
    const end = start < 0 ? -1 : text.indexOf(range.to, start + range.from.length);
    if (!(start > 0 && end > start)) {
      throw new Error(`admin.js has no "${range.name}" range: from "${range.from.trim()}" to "${range.to.trim()}"`);
    }
    return { name: range.name, text: text.slice(start, end) };
  });
}
