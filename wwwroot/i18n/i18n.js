/*
 * The web pages' words loader (PLAN §4.14a, §4.14b B7 and B9, §4.14e). It picks the page's
 * language, loads the shared catalog and the page's surface catalog from
 * /i18n/<surface>/<lang>.json with English as the fallback, and answers t, plural, num, date and
 * ago in that language. It holds no words: the only exception is the bilingual line shown when
 * even the English catalogs cannot load, whose button tries again. A page calls
 * OctoI18n.start({ render }) once and sends its calls through OctoI18n.fetch (or merges
 * OctoI18n.headers()), so the server answers in the page's language. OctoI18n.globe() is the
 * language control; a switch reloads nothing but the catalogs and calls render again.
 *
 * The language, first that applies: a pin on the page (<html data-i18n-lang>, for a surface not
 * keyed yet); the choice saved in localStorage['octo.language'] ('system', 'en' or 'ru'); lang=
 * in the address of the hand-over page (<html data-i18n-handover>), saved on arrival; the
 * browser's languages; English.
 */
(function () {
  'use strict';

  var SUPPORTED = ['en', 'ru'];
  var CHOICES = ['system', 'en', 'ru'];
  var NATIVE_NAMES = { en: 'English', ru: 'Русский' };
  var STORE_KEY = 'octo.language';
  var HEADER = 'X-Octo-Language';
  var FAILED_LINE = 'Could not load this page. / Не удалось загрузить страницу.';
  var SVG_NS = 'http://www.w3.org/2000/svg';
  var GLOBE_PATH = 'M128,24H128A104,104,0,1,0,232,128A104.12,104.12,0,0,0,128,24ZM215.62,120H175.79C174,83.49,159.94,57.67,148.41,42.4A88.19,88.19,0,0,1,215.63,120ZM96.23,136H159.77C157.46,177.61,137.54,203.11,128,213C118.45,203.1,98.54,177.6,96.23,136ZM96.23,120C98.54,78.39,118.46,52.89,128,43C137.55,52.93,157.46,78.43,159.77,120ZM107.59,42.4C96.06,57.67,82,83.49,80.21,120H40.37A88.19,88.19,0,0,1,107.59,42.4ZM40.37,136H80.21C82.03,172.51,96.06,198.33,107.59,213.6A88.19,88.19,0,0,1,40.37,136ZM148.37,213.6C159.9,198.33,173.93,172.51,175.75,136H215.59A88.19,88.19,0,0,1,148.41,213.6Z';

  var state = {
    choice: 'system',
    lang: 'en',
    surface: null,
    pinned: false,
    render: null,
    listeners: [],
    globes: [],
    failure: null,
    catalogs: { en: null, ru: null }
  };
  var files = {};

  function hasOwn(object, key) {
    return object !== null && typeof object === 'object' && Object.prototype.hasOwnProperty.call(object, key);
  }

  function supported(tag) {
    var primary = String(tag === null || tag === undefined ? '' : tag).trim().toLowerCase().split(/[-_]/)[0];
    return SUPPORTED.indexOf(primary) >= 0 ? primary : null;
  }

  function browserLanguage(languages) {
    var list = languages && languages.length ? languages : [];
    for (var i = 0; i < list.length; i += 1) {
      var found = supported(list[i]);
      if (found) return found;
    }
    return 'en';
  }

  function pickLanguage(input) {
    var browser = browserLanguage(input.languages);
    if (input.pin !== null && input.pin !== undefined) {
      return { lang: supported(input.pin) || 'en', choice: 'system', pinned: true, save: null };
    }
    if (input.stored === 'en' || input.stored === 'ru') {
      return { lang: input.stored, choice: input.stored, pinned: false, save: null };
    }
    if (input.stored !== 'system' && input.handover) {
      var linked = supported(input.link);
      if (linked) return { lang: linked, choice: linked, pinned: false, save: linked };
    }
    return { lang: browser, choice: 'system', pinned: false, save: null };
  }

  function readStored() {
    try {
      var stored = window.localStorage.getItem(STORE_KEY);
      return CHOICES.indexOf(stored) >= 0 ? stored : null;
    } catch (e) {
      return null;
    }
  }

  function store(choice) {
    try {
      window.localStorage.setItem(STORE_KEY, choice);
    } catch (e) {
      console.warn('octo-i18n:not-saved', choice);
    }
  }

  function linkLanguage() {
    var search = (window.location && window.location.search) || '';
    var match = /[?&]lang=([^&#]*)/.exec(search);
    if (!match) return null;
    try {
      return decodeURIComponent(match[1].replace(/\+/g, ' '));
    } catch (e) {
      return null;
    }
  }

  function navigatorLanguages() {
    var nav = window.navigator || {};
    if (nav.languages && nav.languages.length) return nav.languages;
    return nav.language ? [nav.language] : [];
  }

  function readPage() {
    var html = document.documentElement;
    var surface = html.getAttribute('data-i18n-surface');
    return {
      surface: surface && /^[a-z]+$/.test(surface) ? surface : null,
      pin: html.hasAttribute('data-i18n-lang') ? html.getAttribute('data-i18n-lang') : null,
      handover: html.hasAttribute('data-i18n-handover')
    };
  }

  function isCatalog(data) {
    return hasOwn(data, 'strings') && hasOwn(data, 'plurals')
      && data.strings !== null && typeof data.strings === 'object'
      && data.plurals !== null && typeof data.plurals === 'object';
  }

  async function loadFile(url) {
    if (files[url]) return files[url];
    var res = await window.fetch(url, { credentials: 'same-origin' });
    if (!res || !res.ok) throw new Error('octo-i18n:' + url);
    var data = await res.json();
    if (!isCatalog(data)) throw new Error('octo-i18n:' + url);
    files[url] = data;
    return data;
  }

  async function loadLanguage(lang) {
    var names = state.surface ? ['shared', state.surface] : ['shared'];
    var loaded = await Promise.all(names.map(function (name) {
      return loadFile('/i18n/' + name + '/' + lang + '.json');
    }));
    var merged = { strings: {}, plurals: {} };
    loaded.forEach(function (catalog) {
      Object.keys(catalog.strings).forEach(function (key) { merged.strings[key] = catalog.strings[key]; });
      Object.keys(catalog.plurals).forEach(function (key) { merged.plurals[key] = catalog.plurals[key]; });
    });
    return merged;
  }

  async function load(lang) {
    var own = lang === 'en' ? null : loadLanguage(lang).catch(function () {
      console.warn('octo-i18n:catalog-failed', lang);
      return null;
    });
    var both = await Promise.all([loadLanguage('en'), own]);
    state.catalogs.en = both[0];
    if (both[1]) {
      state.catalogs[lang] = both[1];
      return lang;
    }
    return 'en';
  }

  function lookup(kind, key) {
    var own = state.catalogs[state.lang];
    if (own && hasOwn(own[kind], key)) return { value: own[kind][key], lang: state.lang };
    var english = state.catalogs.en;
    if (state.lang !== 'en') console.warn('octo-i18n:missing-key', state.lang, key);
    if (english && hasOwn(english[kind], key)) return { value: english[kind][key], lang: 'en' };
    console.warn('octo-i18n:missing-key', 'en', key);
    return null;
  }

  function formatNumber(n, lang) {
    return new Intl.NumberFormat(lang).format(n);
  }

  function fill(template, values, lang, key, ownCount) {
    var used = {};
    var out = String(template).replace(/\{([A-Za-z0-9_]+)\}/g, function (all, name) {
      if (!hasOwn(values, name)) {
        console.warn('octo-i18n:missing-value', key, name);
        return all;
      }
      used[name] = true;
      var value = values[name];
      return typeof value === 'number' ? formatNumber(value, lang) : String(value);
    });
    Object.keys(values).forEach(function (name) {
      if (!used[name] && !(ownCount && name === 'count')) console.warn('octo-i18n:unused-value', key, name);
    });
    return out;
  }

  function t(key, args) {
    var found = lookup('strings', key);
    return found ? fill(found.value, args || {}, found.lang, key, false) : key;
  }

  function plural(key, n, args) {
    var found = lookup('plurals', key);
    if (!found) return key;
    var form = new Intl.PluralRules(found.lang).select(n);
    var template = hasOwn(found.value, form) ? found.value[form] : found.value.other;
    if (typeof template !== 'string') return key;
    var values = Object.assign({}, args || {}, { count: n });
    return fill(template, values, found.lang, key, true);
  }

  function num(n) {
    return formatNumber(n, state.lang);
  }

  function toDate(value) {
    if (value === null || value === undefined || value === '') return null;
    var date = value instanceof Date ? value : new Date(value);
    return isNaN(date.getTime()) ? null : date;
  }

  function date(value, options) {
    var when = toDate(value);
    return when ? new Intl.DateTimeFormat(state.lang, options || { dateStyle: 'medium' }).format(when) : '';
  }

  function ago(value, now) {
    var when = toDate(value);
    if (!when) return '';
    var relative = new Intl.RelativeTimeFormat(state.lang, { numeric: 'auto' });
    var seconds = Math.max(0, Math.round(((now === undefined ? Date.now() : now) - when.getTime()) / 1000));
    if (seconds < 60) return relative.format(0, 'second');
    var minutes = Math.round(seconds / 60);
    if (minutes < 60) return relative.format(-minutes, 'minute');
    var hours = Math.round(minutes / 60);
    if (hours < 24) return relative.format(-hours, 'hour');
    var days = Math.round(hours / 24);
    if (days < 30) return relative.format(-days, 'day');
    return date(when);
  }

  function headers(extra) {
    var out = {};
    if (extra && typeof extra.forEach === 'function' && !Array.isArray(extra)) {
      extra.forEach(function (value, name) { out[name] = value; });
    } else if (Array.isArray(extra)) {
      extra.forEach(function (pair) { out[pair[0]] = pair[1]; });
    } else if (extra) {
      Object.keys(extra).forEach(function (name) { out[name] = extra[name]; });
    }
    Object.keys(out).forEach(function (name) {
      if (name.toLowerCase() === HEADER.toLowerCase()) delete out[name];
    });
    out[HEADER] = state.lang;
    return out;
  }

  function send(input, init) {
    var options = Object.assign({}, init || {});
    options.headers = headers(options.headers);
    return window.fetch(input, options);
  }

  function paintGlobe(select) {
    select.setAttribute('aria-label', t('shared.language.label'));
    var options = select.options;
    options[0].textContent = t('shared.language.browser');
    options[1].textContent = NATIVE_NAMES.en;
    options[2].textContent = NATIVE_NAMES.ru;
    select.value = state.choice;
  }

  function paintGlobes() {
    state.globes = state.globes.filter(function (select) { return select.isConnected !== false; });
    state.globes.forEach(paintGlobe);
  }

  function globe() {
    if (state.pinned) return null;
    var label = document.createElement('label');
    label.className = 'octo-globe';
    var icon = document.createElementNS(SVG_NS, 'svg');
    icon.setAttribute('class', 'octo-globe-icon');
    icon.setAttribute('viewBox', '0 0 256 256');
    icon.setAttribute('aria-hidden', 'true');
    icon.setAttribute('focusable', 'false');
    var path = document.createElementNS(SVG_NS, 'path');
    path.setAttribute('d', GLOBE_PATH);
    path.setAttribute('fill', 'currentColor');
    icon.appendChild(path);
    var select = document.createElement('select');
    select.className = 'octo-globe-pick';
    CHOICES.forEach(function (choice) {
      var option = document.createElement('option');
      option.setAttribute('value', choice);
      if (choice !== 'system') option.setAttribute('lang', choice);
      select.appendChild(option);
    });
    select.addEventListener('change', function () { choose(select.value); });
    label.appendChild(icon);
    label.appendChild(select);
    state.globes.push(select);
    paintGlobe(select);
    return label;
  }

  function clearFailure() {
    if (state.failure) state.failure.remove();
    state.failure = null;
  }

  function showFailure(lang) {
    if (state.failure) {
      state.failure.querySelector('button').disabled = false;
      return;
    }
    var box = document.createElement('div');
    box.className = 'octo-i18n-failed';
    box.setAttribute('role', 'alert');
    var button = document.createElement('button');
    button.setAttribute('type', 'button');
    button.className = 'octo-i18n-retry';
    var mark = document.createElement('span');
    mark.setAttribute('aria-hidden', 'true');
    mark.textContent = '↻ ';
    button.appendChild(mark);
    button.appendChild(document.createTextNode(FAILED_LINE));
    button.addEventListener('click', function () {
      button.disabled = true;
      run(lang);
    });
    box.appendChild(button);
    document.body.insertBefore(box, document.body.firstChild);
    state.failure = box;
  }

  function notify() {
    if (state.render) state.render(state.lang);
    state.listeners.slice().forEach(function (listener) { listener(state.lang); });
    paintGlobes();
  }

  async function run(lang) {
    var got;
    try {
      got = await load(lang);
    } catch (e) {
      console.warn('octo-i18n:catalog-failed', 'en');
      showFailure(lang);
      return false;
    }
    clearFailure();
    state.lang = got;
    document.documentElement.setAttribute('lang', got);
    notify();
    return true;
  }

  function start(options) {
    var page = readPage();
    state.surface = page.surface;
    state.render = options && typeof options.render === 'function' ? options.render : null;
    var picked = pickLanguage({
      pin: page.pin,
      stored: readStored(),
      handover: page.handover,
      link: page.handover ? linkLanguage() : null,
      languages: navigatorLanguages()
    });
    state.pinned = picked.pinned;
    state.choice = picked.choice;
    if (picked.save) store(picked.save);
    return run(picked.lang);
  }

  function choose(choice) {
    if (state.pinned || CHOICES.indexOf(choice) < 0) return Promise.resolve(false);
    store(choice);
    state.choice = choice;
    return run(choice === 'system' ? browserLanguage(navigatorLanguages()) : choice);
  }

  function onChange(listener) {
    state.listeners.push(listener);
    return function () {
      state.listeners = state.listeners.filter(function (item) { return item !== listener; });
    };
  }

  window.OctoI18n = {
    start: start,
    choose: choose,
    t: t,
    plural: plural,
    num: num,
    date: date,
    ago: ago,
    fetch: send,
    headers: headers,
    globe: globe,
    onChange: onChange,
    pickLanguage: pickLanguage,
    get lang() { return state.lang; },
    get choice() { return state.choice; },
    get pinned() { return state.pinned; }
  };
})();
