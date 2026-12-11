/*
 * Where to get Octo on each device: one list for the dashboard (Status tiles, About & updates)
 * and the Family join and sign-in pages. Every link goes to octoplayer.app (which always names
 * the current files) or to the F-Droid address; nothing here is fetched.
 */
(function () {
  'use strict';

  var SITE = 'https://octoplayer.app';
  var GET_APPS = SITE + '/#get-apps';
  var FDROID = 'https://winters27.github.io/octo/fdroid/';

  var APPS = {
    site: SITE,
    getApps: GET_APPS,
    rows: [
      { id: 'iphone', name: 'iPhone and iPad', tile: 'Beta on TestFlight', icon: 'phone',
        note: 'Join the beta on TestFlight. The public link is coming soon.',
        actions: [{ label: 'How to join', href: SITE + '/testflight/', primary: true }] },
      { id: 'android', name: 'Android', tile: 'Our F-Droid repo or APK', icon: 'android',
        note: 'Android 10 and newer. Our F-Droid repo keeps it updated.',
        actions: [{ label: 'Add to F-Droid', href: FDROID, primary: true }, { label: 'APK', href: GET_APPS }] },
      { id: 'windows', name: 'Windows', tile: 'Installer or portable', icon: 'desktop',
        note: '64-bit. Installer (.msi) or a portable .zip.',
        actions: [{ label: 'Download', href: GET_APPS, primary: true }] },
      { id: 'mac', name: 'Mac', tile: 'Coming soon', icon: 'laptop', soon: true,
        note: 'Apple silicon. Until then, other music apps work.',
        actions: [] },
      { id: 'linux', name: 'Linux', tile: 'AppImage, deb, rpm', icon: 'terminal',
        note: 'AppImage, Flatpak, .deb, .rpm and Arch.',
        actions: [{ label: 'Download', href: GET_APPS, primary: true }] }
    ]
  };

  var NS = 'http://www.w3.org/2000/svg';
  var GLYPH = {
    "phone": { box: "0 0 256 256", d: "M176,16H80A24,24,0,0,0,56,40V216a24,24,0,0,0,24,24h96a24,24,0,0,0,24-24V40A24,24,0,0,0,176,16ZM72,64H184V192H72Zm8-32h96a8,8,0,0,1,8,8v8H72V40A8,8,0,0,1,80,32Zm96,192H80a8,8,0,0,1-8-8v-8H184v8A8,8,0,0,1,176,224Z" },
    "android": { box: "0 0 256 256", d: "M176,148a12,12,0,1,1-12-12A12,12,0,0,1,176,148ZM92,136a12,12,0,1,0,12,12A12,12,0,0,0,92,136Zm148,24v24a16,16,0,0,1-16,16H32a16,16,0,0,1-16-16V161.13A113.38,113.38,0,0,1,51.4,78.72L26.34,53.66A8,8,0,0,1,37.66,42.34L63.82,68.5a111.43,111.43,0,0,1,128.55-.19l26-26a8,8,0,0,1,11.32,11.32L204.82,78.5c.75.71,1.5,1.43,2.24,2.17A111.25,111.25,0,0,1,240,160Zm-16,0a96,96,0,0,0-96-96h-.34C74.91,64.18,32,107.75,32,161.13V184H224Z" },
    "desktop": { box: "0 0 256 256", d: "M208,40H48A24,24,0,0,0,24,64V176a24,24,0,0,0,24,24h72v16H96a8,8,0,0,0,0,16h64a8,8,0,0,0,0-16H136V200h72a24,24,0,0,0,24-24V64A24,24,0,0,0,208,40ZM48,56H208a8,8,0,0,1,8,8v80H40V64A8,8,0,0,1,48,56ZM208,184H48a8,8,0,0,1-8-8V160H216v16A8,8,0,0,1,208,184Z" },
    "laptop": { box: "0 0 256 256", d: "M232,168h-8V72a24,24,0,0,0-24-24H56A24,24,0,0,0,32,72v96H24a8,8,0,0,0-8,8v16a24,24,0,0,0,24,24H216a24,24,0,0,0,24-24V176A8,8,0,0,0,232,168ZM48,72a8,8,0,0,1,8-8H200a8,8,0,0,1,8,8v96H48ZM224,192a8,8,0,0,1-8,8H40a8,8,0,0,1-8-8v-8H224ZM152,88a8,8,0,0,1-8,8H112a8,8,0,0,1,0-16h32A8,8,0,0,1,152,88Z" },
    "terminal": { box: "0 0 256 256", d: "M128,128a8,8,0,0,1-3,6.25l-40,32a8,8,0,1,1-10-12.5L107.19,128,75,102.25a8,8,0,1,1,10-12.5l40,32A8,8,0,0,1,128,128Zm48,24H136a8,8,0,0,0,0,16h40a8,8,0,0,0,0-16Zm56-96V200a16,16,0,0,1-16,16H40a16,16,0,0,1-16-16V56A16,16,0,0,1,40,40H216A16,16,0,0,1,232,56ZM216,200V56H40V200H216Z" },
    "arrow-up-right": { box: "0 0 256 256", d: "M200,64V168a8,8,0,0,1-16,0V83.31L69.66,197.66a8,8,0,0,1-11.32-11.32L172.69,72H88a8,8,0,0,1,0-16H192A8,8,0,0,1,200,64Z", fill: null }
  };

  function glyph(doc, name, cls) {
    var mark = GLYPH[name];
    var svg = doc.createElementNS(NS, 'svg');
    svg.setAttribute('viewBox', mark.box);
    svg.setAttribute('fill', 'currentColor');
    svg.setAttribute('class', cls || 'app-ico');
    svg.setAttribute('aria-hidden', 'true');
    var path = doc.createElementNS(NS, 'path');
    path.setAttribute('d', mark.d);
    svg.appendChild(path);
    return svg;
  }


  function el(doc, tag, cls, text) {
    var node = doc.createElement(tag);
    if (cls) node.className = cls;
    if (text) node.textContent = text;
    return node;
  }

  function link(doc, label, href, cls) {
    var a = el(doc, 'a', cls, label);
    a.href = href;
    a.target = '_blank';
    a.rel = 'noopener';
    return a;
  }

  function byId(id) {
    return APPS.rows.filter(function (row) { return row.id === id; })[0] || null;
  }

  // Which row is this device. A Mac browser is "mac" even though its app is not out yet, so the
  // join page can say so instead of guessing Windows.
  function thisDevice(ua, touchPoints) {
    ua = ua || '';
    if (/android/i.test(ua)) return 'android';
    if (/iphone|ipad|ipod/i.test(ua) || (/macintosh/i.test(ua) && touchPoints > 1)) return 'iphone';
    if (/windows/i.test(ua)) return 'windows';
    if (/macintosh|mac os x/i.test(ua)) return 'mac';
    if (/linux|x11|cros/i.test(ua)) return 'linux';
    return 'windows';
  }

  // Five tiles for the Status card. A row with a link is one link; Mac has none yet.
  function tiles(doc) {
    var grid = el(doc, 'div', 'app-tiles');
    APPS.rows.forEach(function (row) {
      var tile = row.soon ? el(doc, 'div', 'app-tile soon') : link(doc, '', row.actions[0].href, 'app-tile');
      tile.appendChild(glyph(doc, row.icon));
      tile.appendChild(el(doc, 'span', 'app-tile-name', row.name));
      tile.appendChild(el(doc, 'span', 'app-tile-note', row.tile));
      if (!row.soon) tile.appendChild(glyph(doc, 'arrow-up-right', 'app-tile-go'));
      grid.appendChild(tile);
    });
    return grid;
  }

  function rowNode(doc, row, here, look) {
    var node = el(doc, 'div', 'app-row');
    var main = el(doc, 'div', 'app-row-main');
    var ico = el(doc, 'span', 'app-row-ico');
    ico.appendChild(glyph(doc, row.icon));
    main.appendChild(ico);
    var info = el(doc, 'div', 'set-info');
    var title = el(doc, 'div', 'set-info-t', row.name);
    if (here) title.appendChild(el(doc, 'span', 'app-tag app-tag-here', 'This device'));
    info.appendChild(title);
    info.appendChild(el(doc, 'div', 'set-info-d', row.note));
    main.appendChild(info);
    node.appendChild(main);
    var actions = el(doc, 'div', 'app-row-actions');
    if (row.soon) actions.appendChild(el(doc, 'span', 'app-tag', 'Coming soon'));
    row.actions.forEach(function (action) {
      var tone = !action.primary || look === 'quiet' ? 'btn btn-sm btn-ghost' : look === 'filled' ? 'btn btn-sm btn-primary' : 'btn btn-sm';
      actions.appendChild(link(doc, action.label, action.href, tone));
    });
    node.appendChild(actions);
    return node;
  }

  // The About list: every row, no row filled.
  function list(doc) {
    var wrap = el(doc, 'div', 'app-list');
    APPS.rows.forEach(function (row) { wrap.appendChild(rowNode(doc, row, false, 'plain')); });
    return wrap;
  }

  // The Family list: this device's row first with its one filled button, the others folded
  // under "Other devices". `extra` maps a row id to a node drawn under that row.
  function deviceList(doc, firstId, extra) {
    extra = extra || {};
    var wrap = el(doc, 'div', 'app-list');
    var others = null;
    function place(row, parent) {
      var node = rowNode(doc, row, row.id === firstId, row.id === firstId ? 'filled' : 'quiet');
      if (extra[row.id]) {
        var group = el(doc, 'div', 'app-row-group');
        group.appendChild(node);
        group.appendChild(extra[row.id]);
        parent.appendChild(group);
      } else {
        parent.appendChild(node);
      }
    }
    var first = byId(firstId);
    if (first) place(first, wrap);
    APPS.rows.forEach(function (row) {
      if (row.id === firstId) return;
      if (!others) {
        others = el(doc, 'details', 'app-others');
        others.appendChild(el(doc, 'summary', null, first ? 'Other devices' : 'All devices'));
        wrap.appendChild(others);
      }
      place(row, others);
    });
    return wrap;
  }

  var api = { data: APPS, glyph: glyph, tiles: tiles, list: list, deviceList: deviceList, thisDevice: thisDevice };
  if (typeof window !== 'undefined') { window.OCTO_APPS = APPS; window.OctoApps = api; }
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})();
