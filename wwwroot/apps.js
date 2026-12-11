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
  var APPS_REPO = 'https://github.com/winters27/octo-player';

  var APPS = {
    site: SITE,
    getApps: GET_APPS,
    rows: [
      { id: 'iphone', name: 'iPhone', tile: 'Beta on TestFlight', icon: ['phone'],
        note: 'iOS 26 and newer. Today: sideload it with AltStore or SideStore',
        actions: [
          { kind: 'get', label: 'Get the iPhone beta', sub: 'on TestFlight, opening soon', href: SITE + '/testflight/' },
          { label: 'Sideload the .ipa', href: SITE + '/testflight/#today', quiet: true }] },
      { id: 'android', name: 'Android', tile: 'F\u2011Droid repo or APK', icon: ['android'],
        note: 'Android 10 and newer. F\u2011Droid keeps it updated',
        actions: [
          { kind: 'get', label: 'Get it for Android', sub: 'via our F\u2011Droid repo', href: FDROID, out: true },
          { label: 'APK on GitHub', href: APPS_REPO + '/releases/latest', quiet: true, out: true }] },
      { id: 'windows', name: 'Windows', tile: 'Installer or portable', icon: ['windows'],
        note: '64-bit. Installer (.msi) or portable .zip',
        actions: [{ label: 'Get it on GitHub', href: APPS_REPO + '/releases/latest', primary: true, out: true }] },
      { id: 'mac', name: 'Mac', tile: 'Coming soon', icon: ['laptop'], soon: true,
        note: 'For Apple silicon. Until then, any compatible music app works',
        actions: [] },
      { id: 'linux', name: 'Linux', tile: 'AppImage, deb, rpm', icon: ['ubuntu', 'fedora', 'arch'],
        note: 'AppImage, Flatpak, .deb, .rpm and Arch',
        actions: [{ label: 'Get it on GitHub', href: APPS_REPO + '/releases/latest', primary: true, out: true }] }
    ]
  };

  var NS = 'http://www.w3.org/2000/svg';
  var GLYPH = {
    "phone": { box: "0 0 256 256", d: "M176,16H80A24,24,0,0,0,56,40V216a24,24,0,0,0,24,24h96a24,24,0,0,0,24-24V40A24,24,0,0,0,176,16ZM72,64H184V192H72Zm8-32h96a8,8,0,0,1,8,8v8H72V40A8,8,0,0,1,80,32Zm96,192H80a8,8,0,0,1-8-8v-8H184v8A8,8,0,0,1,176,224Z" },
    "laptop": { box: "0 0 256 256", d: "M232,168h-8V72a24,24,0,0,0-24-24H56A24,24,0,0,0,32,72v96H24a8,8,0,0,0-8,8v16a24,24,0,0,0,24,24H216a24,24,0,0,0,24-24V176A8,8,0,0,0,232,168ZM48,72a8,8,0,0,1,8-8H200a8,8,0,0,1,8,8v96H48ZM224,192a8,8,0,0,1-8,8H40a8,8,0,0,1-8-8v-8H224ZM152,88a8,8,0,0,1-8,8H112a8,8,0,0,1,0-16h32A8,8,0,0,1,152,88Z" },
    android: { box: "0 0 24 24", d: "M18.4395 5.5586c-.675 1.1664-1.352 2.3318-2.0274 3.498-.0366-.0155-.0742-.0286-.1113-.043-1.8249-.6957-3.484-.8-4.42-.787-1.8551.0185-3.3544.4643-4.2597.8203-.084-.1494-1.7526-3.021-2.0215-3.4864a1.1451 1.1451 0 0 0-.1406-.1914c-.3312-.364-.9054-.4859-1.379-.203-.475.282-.7136.9361-.3886 1.5019 1.9466 3.3696-.0966-.2158 1.9473 3.3593.0172.031-.4946.2642-1.3926 1.0177C2.8987 12.176.452 14.772 0 18.9902h24c-.119-1.1108-.3686-2.099-.7461-3.0683-.7438-1.9118-1.8435-3.2928-2.7402-4.1836a12.1048 12.1048 0 0 0-2.1309-1.6875c.6594-1.122 1.312-2.2559 1.9649-3.3848.2077-.3615.1886-.7956-.0079-1.1191a1.1001 1.1001 0 0 0-.8515-.5332c-.5225-.0536-.9392.3128-1.0488.5449zm-.0391 8.461c.3944.5926.324 1.3306-.1563 1.6503-.4799.3197-1.188.0985-1.582-.4941-.3944-.5927-.324-1.3307.1563-1.6504.4727-.315 1.1812-.1086 1.582.4941zM7.207 13.5273c.4803.3197.5506 1.0577.1563 1.6504-.394.5926-1.1038.8138-1.584.4941-.48-.3197-.5503-1.0577-.1563-1.6504.4008-.6021 1.1087-.8106 1.584-.4941z", fill: "#3DDC84" },
    windows: { box: "0 0 24 24", d: "M0 0h11.4v11.4H0zM12.6 0H24v11.4H12.6zM0 12.6h11.4V24H0zM12.6 12.6H24V24H12.6z", fill: "#0078D4" },
    ubuntu: { box: "0 0 24 24", d: "M17.61.455a3.41 3.41 0 0 0-3.41 3.41 3.41 3.41 0 0 0 3.41 3.41 3.41 3.41 0 0 0 3.41-3.41 3.41 3.41 0 0 0-3.41-3.41zM12.92.8C8.923.777 5.137 2.941 3.148 6.451a4.5 4.5 0 0 1 .26-.007 4.92 4.92 0 0 1 2.585.737A8.316 8.316 0 0 1 12.688 3.6 4.944 4.944 0 0 1 13.723.834 11.008 11.008 0 0 0 12.92.8zm9.226 4.994a4.915 4.915 0 0 1-1.918 2.246 8.36 8.36 0 0 1-.273 8.303 4.89 4.89 0 0 1 1.632 2.54 11.156 11.156 0 0 0 .559-13.089zM3.41 7.932A3.41 3.41 0 0 0 0 11.342a3.41 3.41 0 0 0 3.41 3.409 3.41 3.41 0 0 0 3.41-3.41 3.41 3.41 0 0 0-3.41-3.41zm2.027 7.866a4.908 4.908 0 0 1-2.915.358 11.1 11.1 0 0 0 7.991 6.698 11.234 11.234 0 0 0 2.422.249 4.879 4.879 0 0 1-.999-2.85 8.484 8.484 0 0 1-.836-.136 8.304 8.304 0 0 1-5.663-4.32zm11.405.928a3.41 3.41 0 0 0-3.41 3.41 3.41 3.41 0 0 0 3.41 3.41 3.41 3.41 0 0 0 3.41-3.41 3.41 3.41 0 0 0-3.41-3.41z", fill: "#E95420" },
    fedora: { box: "0 0 24 24", d: "M12.001 0C5.376 0 .008 5.369.004 11.992H.002v9.287h.002A2.726 2.726 0 0 0 2.73 24h9.275c6.626-.004 11.993-5.372 11.993-11.997C23.998 5.375 18.628 0 12 0zm2.431 4.94c2.015 0 3.917 1.543 3.917 3.671 0 .197.001.395-.03.619a1.002 1.002 0 0 1-1.137.893 1.002 1.002 0 0 1-.842-1.175 2.61 2.61 0 0 0 .013-.337c0-1.207-.987-1.672-1.92-1.672-.934 0-1.775.784-1.777 1.672.016 1.027 0 2.046 0 3.07l1.732-.012c1.352-.028 1.368 2.009.016 1.998l-1.748.013c-.004.826.006.677.002 1.093 0 0 .015 1.01-.016 1.776-.209 2.25-2.124 4.046-4.424 4.046-2.438 0-4.448-1.993-4.448-4.437.073-2.515 2.078-4.492 4.603-4.469l1.409-.01v1.996l-1.409.013h-.007c-1.388.04-2.577.984-2.6 2.47a2.438 2.438 0 0 0 2.452 2.439c1.356 0 2.441-.987 2.441-2.437l-.001-7.557c0-.14.005-.252.02-.407.23-1.848 1.883-3.256 3.754-3.256z", fill: "#51A2DA" },
    arch: { box: "0 0 24 24", d: "M11.39.605C10.376 3.092 9.764 4.72 8.635 7.132c.693.734 1.543 1.589 2.923 2.554-1.484-.61-2.496-1.224-3.252-1.86C6.86 10.842 4.596 15.138 0 23.395c3.612-2.085 6.412-3.37 9.021-3.862a6.61 6.61 0 01-.171-1.547l.003-.115c.058-2.315 1.261-4.095 2.687-3.973 1.426.12 2.534 2.096 2.478 4.409a6.52 6.52 0 01-.146 1.243c2.58.505 5.352 1.787 8.914 3.844-.702-1.293-1.33-2.459-1.929-3.57-.943-.73-1.926-1.682-3.933-2.713 1.38.359 2.367.772 3.137 1.234-6.09-11.334-6.582-12.84-8.67-17.74zM22.898 21.36v-.623h-.234v-.084h.562v.084h-.234v.623h.331v-.707h.142l.167.5.034.107a2.26 2.26 0 01.038-.114l.17-.493H24v.707h-.091v-.593l-.206.593h-.084l-.205-.602v.602h-.091", fill: "#1793D1" },
    clock: { box: "0 0 256 256", d: "M128,24A104,104,0,1,0,232,128,104.11,104.11,0,0,0,128,24Zm0,192a88,88,0,1,1,88-88A88.1,88.1,0,0,1,128,216Zm64-88a8,8,0,0,1-8,8H128a8,8,0,0,1-8-8V72a8,8,0,0,1,16,0v48h48A8,8,0,0,1,192,128Z" },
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
    if (mark.fill) path.setAttribute('fill', mark.fill);
    svg.appendChild(path);
    return svg;
  }


  // A platform's mark: one glyph, or Linux's three side by side.
  function marks(doc, names) {
    if (names.length === 1) return glyph(doc, names[0]);
    var cluster = doc.createElement('span');
    cluster.className = 'app-ico-cluster';
    names.forEach(function (name) { cluster.appendChild(glyph(doc, name, 'app-ico')); });
    return cluster;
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
      tile.appendChild(marks(doc, row.icon));
      tile.appendChild(el(doc, 'span', 'app-tile-name', row.name));
      tile.appendChild(el(doc, 'span', 'app-tile-note', row.tile));
      if (!row.soon) tile.appendChild(glyph(doc, 'arrow-up-right', 'app-tile-go'));
      grid.appendChild(tile);
    });
    return grid;
  }

  // A "get" action is the two-line pill: a label and a small line under it, filled except in a
  // quiet list. Every other action is a small button, the main one a step stronger.
  function actionNode(doc, action, look) {
    if (action.kind === 'get') {
      var pill = link(doc, '', action.href, 'btn btn-get ' + (look === 'quiet' ? 'btn-ghost' : 'btn-primary'));
      var text = el(doc, 'span', 'get-text');
      text.appendChild(el(doc, 'span', 'get-label', action.label));
      text.appendChild(el(doc, 'span', 'get-sub', action.sub));
      pill.appendChild(text);
      if (action.out) pill.appendChild(glyph(doc, 'arrow-up-right', 'icon out'));
      return pill;
    }
    var filled = action.primary && !action.quiet && look === 'filled';
    var button = link(doc, action.label, action.href, filled ? 'btn btn-sm btn-primary' : 'btn btn-sm btn-ghost');
    if (action.out) button.appendChild(glyph(doc, 'arrow-up-right', 'icon out'));
    return button;
  }

  function rowNode(doc, row, here, look) {
    var node = el(doc, 'div', 'app-row');
    var main = el(doc, 'div', 'app-row-main');
    var ico = el(doc, 'span', 'app-row-ico');
    ico.appendChild(marks(doc, row.icon));
    main.appendChild(ico);
    var info = el(doc, 'div', 'set-info');
    var title = el(doc, 'div', 'set-info-t', row.name);
    if (here) title.appendChild(el(doc, 'span', 'app-tag app-tag-here', 'This device'));
    info.appendChild(title);
    info.appendChild(el(doc, 'div', 'set-info-d', row.note));
    main.appendChild(info);
    node.appendChild(main);
    var actions = el(doc, 'div', 'app-row-actions');
    if (row.soon) {
      var soon = el(doc, 'span', 'app-tag');
      soon.appendChild(glyph(doc, 'clock', 'icon'));
      soon.appendChild(el(doc, 'span', null, 'Coming soon'));
      actions.appendChild(soon);
    }
    row.actions.forEach(function (action) { actions.appendChild(actionNode(doc, action, look)); });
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
