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
      { id: 'iphone', name: 'iPhone and iPad', tile: 'Beta on TestFlight', icon: 'apple-logo',
        note: 'Join the beta on TestFlight. The public link is coming soon.',
        actions: [{ label: 'How to join', href: SITE + '/testflight/', primary: true }] },
      { id: 'android', name: 'Android', tile: 'F-Droid or APK', icon: 'android-logo',
        note: 'Android 10 and newer. F-Droid keeps it updated.',
        actions: [{ label: 'Add to F-Droid', href: FDROID, primary: true }, { label: 'APK', href: GET_APPS }] },
      { id: 'windows', name: 'Windows', tile: 'Installer or portable', icon: 'windows-logo',
        note: '64-bit. Installer (.msi) or a portable .zip.',
        actions: [{ label: 'Download', href: GET_APPS, primary: true }] },
      { id: 'mac', name: 'Mac', tile: 'Coming soon', icon: 'apple-logo', soon: true,
        note: 'Apple silicon. Until then, other music apps work.',
        actions: [] },
      { id: 'linux', name: 'Linux', tile: 'AppImage, deb, rpm', icon: 'linux-logo',
        note: 'AppImage, Flatpak, .deb, .rpm and Arch.',
        actions: [{ label: 'Download', href: GET_APPS, primary: true }] }
    ]
  };

  var NS = 'http://www.w3.org/2000/svg';
  var GLYPH = {
    'apple-logo': 'M223.3,169.59a8.07,8.07,0,0,0-2.8-3.4C203.53,154.53,200,134.64,200,120c0-17.67,13.47-33.06,21.5-40.67a8,8,0,0,0,0-11.62C208.82,55.74,187.82,48,168,48a72.2,72.2,0,0,0-40,12.13,71.56,71.56,0,0,0-90.71,9.09A74.63,74.63,0,0,0,16,123.4a127.06,127.06,0,0,0,40.14,89.73A39.8,39.8,0,0,0,83.59,224h87.68a39.84,39.84,0,0,0,29.12-12.57,125,125,0,0,0,17.82-24.6C225.23,174,224.33,172,223.3,169.59Zm-34.63,30.94a23.76,23.76,0,0,1-17.4,7.47H83.59a23.82,23.82,0,0,1-16.44-6.51A111.14,111.14,0,0,1,32,123,58.5,58.5,0,0,1,48.65,80.47,54.81,54.81,0,0,1,88,64h.78A55.45,55.45,0,0,1,123,76.28a8,8,0,0,0,10,0A55.44,55.44,0,0,1,168,64a70.64,70.64,0,0,1,36,10.35c-13,14.52-20,30.47-20,45.65,0,23.77,7.64,42.73,22.18,55.3A105.82,105.82,0,0,1,188.67,200.53ZM128.23,30A40,40,0,0,1,167,0h1a8,8,0,0,1,0,16h-1a24,24,0,0,0-23.24,18,8,8,0,1,1-15.5-4Z',
    'android-logo': 'M176,148a12,12,0,1,1-12-12A12,12,0,0,1,176,148ZM92,136a12,12,0,1,0,12,12A12,12,0,0,0,92,136Zm148,24v24a16,16,0,0,1-16,16H32a16,16,0,0,1-16-16V161.13A113.38,113.38,0,0,1,51.4,78.72L26.34,53.66A8,8,0,0,1,37.66,42.34L63.82,68.5a111.43,111.43,0,0,1,128.55-.19l26-26a8,8,0,0,1,11.32,11.32L204.82,78.5c.75.71,1.5,1.43,2.24,2.17A111.25,111.25,0,0,1,240,160Zm-16,0a96,96,0,0,0-96-96h-.34C74.91,64.18,32,107.75,32,161.13V184H224Z',
    'linux-logo': 'M229,214.25A8,8,0,0,1,217.76,213C216.39,211.27,184,169.86,184,88A56,56,0,0,0,72,88c0,81.86-32.37,123.27-33.75,125a8,8,0,0,1-12.51-10c.15-.2,7.69-9.9,15.13-28.74C47.77,156.8,56,127.64,56,88a72,72,0,0,1,144,0c0,39.64,8.23,68.8,15.13,86.28,7.48,18.94,15.06,28.64,15.14,28.74A8,8,0,0,1,229,214.25ZM100,88a12,12,0,1,0,12,12A12,12,0,0,0,100,88Zm68,12a12,12,0,1,0-12,12A12,12,0,0,0,168,100ZM99.58,128.84a8,8,0,0,0-7.15,14.31l32,16a7.94,7.94,0,0,0,7.15,0l32-16a8,8,0,0,0-7.16-14.31L128,143.05ZM128,176a54.07,54.07,0,0,0-47,28.11,8,8,0,1,0,14,7.78,37.35,37.35,0,0,1,66,0,8,8,0,0,0,14-7.78A54.07,54.07,0,0,0,128,176Z',
    'windows-logo': 'M32 40h88v88H32zM136 40h88v88h-88zM32 144h88v72H32zM136 144h88v72h-88z',
    'arrow-up-right': 'M200,64V168a8,8,0,0,1-16,0V83.31L69.66,197.66a8,8,0,0,1-11.32-11.32L172.69,72H88a8,8,0,0,1,0-16H192A8,8,0,0,1,200,64Z'
  };

  function glyph(doc, name, cls) {
    var svg = doc.createElementNS(NS, 'svg');
    svg.setAttribute('viewBox', '0 0 256 256');
    svg.setAttribute('fill', 'currentColor');
    svg.setAttribute('class', cls || 'app-ico');
    svg.setAttribute('aria-hidden', 'true');
    var path = doc.createElementNS(NS, 'path');
    path.setAttribute('d', GLYPH[name]);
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
