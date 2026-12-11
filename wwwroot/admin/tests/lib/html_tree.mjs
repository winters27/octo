// A small reader for index.html, so the page-structure tests can ask "which pane holds this
// form" without a browser. It follows tags only: comments are blanked, script and style bodies
// are skipped, and void elements have no children. Not an HTML parser for pages in general.

const VOID = new Set(['area', 'base', 'br', 'col', 'embed', 'hr', 'img', 'input', 'link', 'meta', 'source', 'track', 'wbr']);
const RAW = new Set(['script', 'style']);

export function parseHtml(html) {
  const text = html.replace(/<!--[\s\S]*?-->/g, comment => comment.replace(/[^\n]/g, ' '));
  const root = { tag: '#root', attrs: {}, parent: null, children: [], inner: 0, innerEnd: text.length };
  const all = [];
  let current = root;
  const token = /<(\/?)([a-zA-Z][\w:-]*)((?:[^>"']|"[^"]*"|'[^']*')*)>/g;
  let match;
  while ((match = token.exec(text))) {
    const [whole, closing, rawTag, rest] = match;
    const tag = rawTag.toLowerCase();
    if (closing) {
      let node = current;
      while (node !== root && node.tag !== tag) node = node.parent;
      if (node !== root) {
        node.innerEnd = match.index;
        current = node.parent;
      }
      continue;
    }
    const attrs = {};
    for (const found of rest.matchAll(/([^\s=/]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+)))?/g)) {
      attrs[found[1]] = found[2] ?? found[3] ?? found[4] ?? '';
    }
    const inner = match.index + whole.length;
    const node = { tag, attrs, parent: current, children: [], inner, innerEnd: inner };
    current.children.push(node);
    all.push(node);
    if (VOID.has(tag) || rest.trimEnd().endsWith('/')) continue;
    if (RAW.has(tag)) {
      const stop = text.indexOf(`</${tag}`, token.lastIndex);
      node.innerEnd = stop < 0 ? text.length : stop;
      token.lastIndex = stop < 0 ? text.length : stop;
      continue;
    }
    current = node;
  }
  return { root, all, text, balanced: current === root };
}

export function* walk(node) {
  for (const child of node.children) {
    yield child;
    yield* walk(child);
  }
}

export function closest(node, test) {
  for (let up = node; up && up.tag !== '#root'; up = up.parent) if (test(up)) return up;
  return null;
}

export function hasClass(node, name) {
  return (node.attrs.class ?? '').split(/\s+/).includes(name);
}

export const paneOf = node => closest(node, n => n.tag === 'section' && 'data-pane' in n.attrs);
export const formOf = node => closest(node, n => n.tag === 'form');

export function textOf(page, node) {
  return page.text.slice(node.inner, node.innerEnd)
    .replace(/<[^>]*>/g, ' ')
    .replace(/&amp;/g, '&').replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&quot;/g, '"').replace(/&#39;/g, "'")
    .replace(/\s+/g, ' ').trim();
}
