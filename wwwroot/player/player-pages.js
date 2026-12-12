// Pages the player draws from their own files: Your account, Shares and Radio stations. Each page
// file calls define(name, page); app.js asks has(name) while it reads the address and opens a
// page through host(shell).show(route), handing it the shell (stage, client, modal, toasts). The
// plain words, dates and address checks those pages share live here too.
(function (root) {
  'use strict';

  const pages = new Map();

  const WORDS = Object.freeze({
    noAnswer: "Octo didn't answer. If it is updating, try again in a minute.",
    tooSlow: 'Octo took too long to answer. Try again.',
    notAllowed: "This account isn't allowed to do that.",
    signIn: 'Your sign-in has run out. Sign out and sign in again.',
    gone: "It's already gone. Someone may have removed it.",
  });

  function define(name, page) {
    if (name && page && typeof page.render === 'function') pages.set(String(name), page);
  }

  function has(name) {
    return pages.has(String(name || ''));
  }

  // The HTTP status of a failed call: the client's own err.status, else the status its message names
  function httpStatus(err) {
    const own = Number(err?.status);
    if (Number.isFinite(own) && own > 0) return own;
    const m = /HTTP (\d{3})\b/.exec(String(err?.message || ''));
    return m ? Number(m[1]) : 0;
  }

  // What went wrong, in words a person reads; '' when they left the page
  function errorWords(err) {
    if (!err || err.aborted || err.name === 'AbortError') return '';
    if (err.timedOut) return WORDS.tooSlow;
    if (err.code === 50) return WORDS.notAllowed;
    if (err.code === 40) return WORDS.signIn;
    if (err.code === 70) return WORDS.gone;
    const status = httpStatus(err);
    if (status >= 500 || status === 404 || err.name === 'TypeError') return WORDS.noAnswer;
    const said = String(err.message || '').trim();
    if (!said || /^Unexpected response/i.test(said) || /^Server returned HTTP/i.test(said)) return WORDS.noAnswer;
    return said;
  }

  // A server time as a date in the person's own zone, like "Dec 18, 2026"; '' when unreadable
  function formatDate(value) {
    const ms = typeof value === 'number' ? value : Date.parse(String(value || ''));
    if (!Number.isFinite(ms)) return '';
    return new Date(ms).toLocaleDateString('en-US', { month: 'short', day: 'numeric', year: 'numeric' });
  }

  // A web address a person typed, trimmed and checked: http or https with a host, else ''
  function webAddress(value) {
    const text = String(value || '').trim();
    if (!text) return '';
    try {
      const url = new URL(text);
      if ((url.protocol !== 'http:' && url.protocol !== 'https:') || !url.hostname) return '';
      return text;
    } catch {
      return '';
    }
  }

  // The host part of an address for a quiet second line ("radio.example.org"); the text itself
  // when it is not an address
  function hostOf(value) {
    try {
      return new URL(String(value || '')).host.replace(/^www\./, '');
    } catch {
      return String(value || '');
    }
  }

  function plural(n, one, many) {
    return `${n} ${n === 1 ? one : many}`;
  }

  async function copyText(text) {
    try {
      await root.navigator.clipboard.writeText(text);
      return true;
    } catch {
      return copyByCommand(text);
    }
  }

  function copyByCommand(text) {
    const doc = root.document;
    if (!doc?.body || typeof doc.execCommand !== 'function') return false;
    const before = doc.activeElement;
    const box = doc.createElement('textarea');
    box.value = text;
    box.setAttribute('readonly', '');
    box.className = 'copy-box';
    doc.body.appendChild(box);
    box.select();
    box.setSelectionRange?.(0, text.length);
    let done = false;
    try {
      done = doc.execCommand('copy') === true;
    } catch {
      done = false;
    }
    box.remove();
    before?.focus?.({ preventScroll: true });
    return done;
  }

  // Opens a page in the stage: a fresh view (the previous one's requests are dropped), the
  // address, the nav, then the page draws itself with the shell and the view's live() check.
  function host(shell) {
    return {
      has,
      show(route, { updateHash = true } = {}) {
        const page = pages.get(route?.name);
        if (!page) return false;
        const view = shell.beginView(route.name);
        if (updateHash) shell.pushHash(`#/${route.name}`);
        shell.setNavActive(page.nav || route.name);
        return page.render({ ...shell, ...view, route });
      },
    };
  }

  root.OctoPlayerPages = {
    WORDS,
    define,
    has,
    host,
    httpStatus,
    errorWords,
    formatDate,
    webAddress,
    hostOf,
    plural,
    copyText,
  };
})(typeof window !== 'undefined' ? window : globalThis);
