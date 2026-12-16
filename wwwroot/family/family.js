/*
 * The Family page, on the dashboard's own shell: a glass sidebar of sections, a page header
 * with its icon tile, and glass cards. Everyone sees "You" (overview, devices, requests, saved
 * songs, their library, audio quality and account); people who manage the family also see
 * "Family" (members, requests to approve, all devices, family playlists and activity).
 * Each person has one login (server, username and the password they chose) that works in any
 * app; devices are tracked as they sign in, never set up here. Everything goes through
 * /api/family; the page keeps no secrets of its own.
 */
(function () {
  'use strict';

  var F = window.OctoFamily;
  var el = F.el;
  var api = F.api;
  var app = document.getElementById('app');
  var session = null;

  // ── Plain words ──────────────────────────────────────────────────────────────────────
  var ROLE_WORDS = {
    Owner: 'Owner',
    CoAdmin: 'Co-admin',
    Member: 'Member',
    Listener: 'Listener',
    Kid: 'Kid',
    Unmanaged: 'Not in the family'
  };

  var PRESETS = {
    CoAdmin: 'Can manage the family and approve requests, and adds songs straight to their own library.',
    Member: 'Adds songs straight to their own library, with up to 50 GB of space.',
    Listener: 'Saves songs from outside the library and asks for copies, up to 10 a week.',
    Kid: 'Hears clean songs only, and every request needs your approval.'
  };

  var OUTSIDE_WORDS = {
    StreamOnly: {
      preset: 'While Outside music is Stream only, hearts save songs found online as links.',
      editor: 'Outside music is Stream only, so hearts save songs found online as links. This choice applies again under Stream and save.',
      requests: 'This server saves songs found online as links, without copies.',
      inbox: 'Outside music is Stream only, so copies can’t be approved now. Waiting requests stay here until it is Stream and save.'
    },
    Off: {
      preset: 'While Outside music is off, songs found online don’t show.',
      editor: 'Outside music is off, so songs found online don’t show on this server. This choice applies again under Stream and save.',
      requests: 'Songs found online are off on this server.',
      inbox: 'Outside music is off, so copies can’t be approved now. Waiting requests stay here until it is Stream and save.',
      plan: 'Songs found online are off on this server.',
      saved: 'Saved songs found online are hidden while outside music is off. They show here again once it is on.'
    }
  };

  // Every preset's abilities, as the server's presets set them.
  var BASE = {
    addToLibrary: 'Direct', musicGoesTo: 'Own', requestQuality: 'Best', autoApprove: true, weeklyRequestLimit: 0, streamCap: 0,
    awayCap: 0, away: true, devicesAtOnce: 0, downloadFiles: true, offlineCopies: true, share: true,
    importPlaylists: true, cleanOnly: false, familyPlaylistsEdit: true, manageFamily: true, approveRequests: true,
    storageLimitGb: 0, instantFromFamily: true
  };
  var PRESET_ABILITIES = {
    CoAdmin: Object.assign({}, BASE),
    Member: Object.assign({}, BASE, { manageFamily: false, approveRequests: false, storageLimitGb: 50 }),
    Listener: Object.assign({}, BASE, {
      addToLibrary: 'Request', autoApprove: false, weeklyRequestLimit: 10, downloadFiles: false, share: false,
      manageFamily: false, approveRequests: false, storageLimitGb: 10
    })
  };
  PRESET_ABILITIES.Kid = Object.assign({}, PRESET_ABILITIES.Listener, {
    requestQuality: 'Mp3', weeklyRequestLimit: 5, cleanOnly: true, familyPlaylistsEdit: false, storageLimitGb: 5,
    instantFromFamily: false
  });

  // The abilities a manager edits, grouped as the edit sheet shows them, each with one line on
  // what it does.
  var ABILITY_GROUPS = [
    { title: 'Listening', fields: [
      { key: 'away', title: 'Listen away from home', help: 'Off keeps their apps and links to your home network.', kind: 'switch' },
      { key: 'streamCap', title: 'Highest quality at home, in kbps', help: '0 means the original file. Their own choice can only go lower.', kind: 'number' },
      { key: 'awayCap', title: 'Highest quality away from home, in kbps', help: '0 means the same as at home.', kind: 'number' },
      { key: 'devicesAtOnce', title: 'Devices playing at once', help: '0 means no limit. The newest device plays.', kind: 'number' },
      { key: 'offlineCopies', title: 'Keep songs for offline', help: 'In the Octo apps, for planes and bad signal.', kind: 'switch' },
      { key: 'downloadFiles', title: 'Download song files', help: 'Off means songs stream only.', kind: 'switch' },
      { key: 'cleanOnly', title: 'Clean songs only', help: 'Songs marked explicit do not play for them.', kind: 'switch' }
    ] },
    { title: 'Adding music', fields: [
      { key: 'addToLibrary', title: 'A heart on a song from outside the library', help: 'What happens when they heart a song Octo found elsewhere.', kind: 'choice',
        options: [['Direct', 'Add it to their library'], ['Request', 'Save it; they can ask for a copy'], ['SaveOnly', 'Save it only']] },
      { key: 'musicGoesTo', title: 'Music goes to', help: 'Where the songs they add and their approved requests land.', kind: 'choice',
        options: [['Own', 'Their own library'], ['Shared', 'The shared library']] },
      { key: 'requestQuality', title: 'Best copy they can ask for', help: 'The highest quality their requests fetch.', kind: 'choice',
        options: [['Best', 'Best there is'], ['Flac', 'FLAC'], ['Mp3', 'MP3']] },
      { key: 'autoApprove', title: 'Approve their requests at once', help: 'Off means each request waits for you.', kind: 'switch' },
      { key: 'instantFromFamily', title: 'Add songs the family already has at once', help: 'No download and no extra space on disk.', kind: 'switch' },
      { key: 'importPlaylists', title: 'Can bring their music', help: 'Playlists and liked songs from Apple Music, Spotify and more.', kind: 'switch' }
    ] },
    { title: 'Sharing', fields: [
      { key: 'share', title: 'Make share links', help: 'Links people outside the family can open.', kind: 'switch' },
      { key: 'familyPlaylistsEdit', title: 'Add to family playlists', help: 'Off means family playlists are to listen to.', kind: 'switch' }
    ] },
    { title: 'Limits', fields: [
      { key: 'weeklyRequestLimit', title: 'Requests a week', help: '0 means no limit.', kind: 'number' },
      { key: 'storageLimitGb', title: 'Space for their own library, in GB', help: '0 means no limit. When it is full, adding a song becomes a request.', kind: 'number' }
    ] },
    { title: 'Managing', owner: true, fields: [
      { key: 'manageFamily', title: 'Manage the family', help: 'Add and edit members, and see everyone’s devices.', kind: 'switch' },
      { key: 'approveRequests', title: 'Approve requests', help: 'Decide on everyone’s requests.', kind: 'switch' }
    ] }
  ];
  var ABILITY_FIELDS = ABILITY_GROUPS.reduce(function (all, g) { return all.concat(g.fields); }, []);

  var QUALITIES = [
    ['Original', 'Original'],
    ['High', 'High'],
    ['Standard', 'Standard'],
    ['DataSaver', 'Data saver']
  ];
  var QUALITY_HELP = {
    Original: 'the file as it is.',
    High: 'about 256 kbps.',
    Standard: 'about 160 kbps.',
    DataSaver: 'about 96 kbps, for slow or metered connections.'
  };

  var STATE_WORDS = {
    Pending: ['Waiting', 'warn'],
    Approved: ['Approved', 'accent'],
    Declined: ['Declined', ''],
    Cancelled: ['Canceled', ''],
    Done: ['In the library', 'good'],
    Failed: ['Failed', 'bad']
  };

  var IMPORT_GUIDE = {
    title: 'Bring your {name}',
    line: 'This opens tunemymusic.com, which turns your lists into a file Octo reads.',
    steps: [
      'Tap Let’s Start, then pick {tile}.',
      'Sign in to {name}, then choose the playlists and liked songs to bring.',
      'Pick Export to file, choose CSV, then tap Export.',
      'Save the file, then come back to Octo.'
    ],
    back: 'Then upload the file below.',
    open: 'Open TuneMyMusic',
    notNow: 'Not now'
  };

  var IMPORT_WORDS = {
    counts: {
      separator: ' · ',
      all: 'All {total} on this server',
      streaming: '{onServer} on this server',
      web: '{web} play from the web',
      notStreaming: '{onServer} of {total} on this server',
      notHere: '{notHere} not here yet',
      keeping: '{keeping} being kept',
      noCopy: '{notFound} no copy found'
    },
    card: {
      title: 'Keep copies here',
      keepAll: 'Keep all {n}',
      pickLists: 'Pick lists instead',
      ask: 'Ask {approver}',
      stop: 'Stop keeping',
      pause: 'Pause',
      resume: 'Resume',
      own: 'They go into your space ({used} of {limit} used), which has room for about {roomFor} more. Octo stops when it’s full.',
      ownNoLimit: 'They go into your space.',
      shared: 'They go into the family library, so everyone in the family can play them.',
      full: 'Your space is full ({used} of {limit}). Ask {owner} for more room.',
      eta: 'Octo keeps up to {perHour} an hour, so this takes at least {eta}. You can listen meanwhile.',
      approval: '{approver} approves keeping copies first. Ask, and Octo starts as soon as they say yes.',
      asked: 'Asked {approver} on {date}. Octo starts once they say yes.',
      progress: '{saving} still to keep',
      progressEta: 'at least {eta} left',
      done: 'Done: {onServer} on this server, {noCopy} with no copy found.',
      doneAll: 'Done: {onServer} on this server.',
      streamOnly: 'This server plays songs from the web and doesn’t keep copies.',
      keepingOff: 'Keeping copies is off on this server, so songs play from the web only.',
      keepingOffAsk: 'Ask {owner} to turn it on.',
      keepingOffNoWeb: 'Keeping copies is off on this server.',
      sent: 'Your lists are in and play from the web now. {approver} approves keeping copies.',
      sentNoWeb: 'Your lists are in. {approver} approves keeping copies.'
    },
    time: {
      hour: '1 hour',
      hours: '{n} hours',
      day: '1 day',
      days: '{n} days'
    },
    switches: {
      stream: 'Play from the web',
      keep: 'Keep copies of songs not on this server'
    },
    notes: {
      kid: 'Songs from the web can’t be checked for clean words, so they don’t play on accounts set to clean songs only.'
    }
  };

  function fill(text, values) {
    return text.replace(/\{(\w+)\}/g, function (whole, key) {
      return Object.prototype.hasOwnProperty.call(values, key) ? String(values[key]) : whole;
    });
  }

  function grouped(n) {
    return (Number(n) || 0).toLocaleString('en-US');
  }

  function etaWords(hours) {
    var h = Math.max(1, Math.ceil(Number(hours) || 0));
    if (h < 48) return h === 1 ? IMPORT_WORDS.time.hour : fill(IMPORT_WORDS.time.hours, { n: h });
    return fill(IMPORT_WORDS.time.days, { n: grouped(Math.ceil(h / 24)) });
  }

  function cleanOnly(me) {
    return !!(me && me.abilities && me.abilities.cleanOnly);
  }

  function stillOpen(sheet, body) {
    return !!sheet && !!sheet.open && sheet.contains(body);
  }

  function qualityWord(q) {
    return q === 'Flac' ? 'FLAC' : q === 'Mp3' ? 'MP3' : 'Best quality';
  }

  function fixIssueLabel(fix) {
    if (!fix || !fix.issue) return '';
    if (fix.issue === 'instrumental') return 'Instrumental or no vocals';
    if (fix.issue === 'qualityGlitch') return 'Glitchy, cut off, or low quality';
    if (fix.issue === 'wrongVersion') {
      var detail = {
        clean: 'Clean instead of explicit',
        liveOrAcoustic: 'Live or acoustic',
        remixOrSpeed: 'Remix or speed change',
        differentSong: 'Different song'
      }[fix.mismatch];
      return detail ? 'Wrong version · ' + detail : 'Wrong version';
    }
    return String(fix.issue);
  }

  function badge(text, tone) {
    return el('span', { class: 'fam-badge' + (tone ? ' ' + tone : '') }, text);
  }

  function stateBadge(state) {
    var words = STATE_WORDS[state] || [state, ''];
    return badge(words[0], words[1]);
  }

  function placeBadge(place) {
    return place === 'Away' ? badge('Away', 'warn') : badge('Home', 'good');
  }

  function meter(used, limitBytes, words) {
    var pct = limitBytes > 0 ? Math.min(100, Math.round((used / limitBytes) * 100)) : 0;
    var full = limitBytes > 0 && used >= limitBytes;
    return el('div', { class: 'fam-meter' },
      el('div', { class: 'fam-meter-line' },
        el('span', null, words),
        el('span', { class: 'fam-meter-n' }, limitBytes > 0 ? F.bytes(used) + ' of ' + F.bytes(limitBytes) : F.bytes(used) + ', no limit')),
      el('div', { class: 'fam-bar' + (full ? ' full' : ''), role: 'progressbar', 'aria-label': words, 'aria-valuemin': 0, 'aria-valuemax': 100, 'aria-valuenow': pct },
        el('span', { style: 'width:' + (limitBytes > 0 ? pct : 0) + '%' })));
  }

  function countMeter(used, limit, words) {
    var pct = limit > 0 ? Math.min(100, Math.round((used / limit) * 100)) : 0;
    return el('div', { class: 'fam-meter' },
      el('div', { class: 'fam-meter-line' },
        el('span', null, words),
        el('span', { class: 'fam-meter-n' }, limit > 0 ? used + ' of ' + limit : used + ', no limit')),
      el('div', { class: 'fam-bar' + (limit > 0 && used >= limit ? ' full' : ''), role: 'progressbar', 'aria-label': words, 'aria-valuemin': 0, 'aria-valuemax': 100, 'aria-valuenow': pct },
        el('span', { style: 'width:' + pct + '%' })));
  }

  function outsideWords(kind) {
    var mode = session && session.outsideMusic;
    return (Object.prototype.hasOwnProperty.call(OUTSIDE_WORDS, mode) && OUTSIDE_WORDS[mode][kind]) || '';
  }

  function outsideNote(kind) {
    var words = outsideWords(kind);
    return words ? el('div', { class: 'set-held-note' }, words) : null;
  }

  function presetWords(preset) {
    return [PRESETS[preset], outsideWords('preset')].filter(Boolean).join(' ');
  }

  // A member's abilities in plain words.
  function planLines(a) {
    var lines = [];
    var add = function (on, text) { lines.push(el('li', { class: on ? '' : 'off' }, text)); };
    var off = outsideWords('plan');
    if (off) add(false, off);
    else if (a.addToLibrary === 'Direct') add(true, 'A heart on a song from outside the library adds it to your library.');
    else if (a.addToLibrary === 'Request') add(true, 'A heart on a song from outside the library saves it, and you can ask for a copy.');
    else add(true, 'A heart on a song from outside the library saves it to play any time.');
    if (a.musicGoesTo === 'Shared' && a.addToLibrary !== 'SaveOnly') add(true, 'Songs added for you go to the shared library.');
    if (a.addToLibrary !== 'SaveOnly') {
      add(true, 'You can ask for ' + (a.requestQuality === 'Best' ? 'the best copy there is' : a.requestQuality === 'Flac' ? 'FLAC copies' : 'MP3 copies') +
        (a.autoApprove ? ', and requests are approved at once.' : '; each request waits for approval.'));
    }
    if (a.streamCap > 0) add(true, 'Songs stream at up to ' + a.streamCap + ' kbps at home.');
    if (!a.away) add(false, 'Listening away from home is off.');
    else if (a.awayCap > 0) add(true, 'Away from home, songs stream at up to ' + a.awayCap + ' kbps.');
    else add(true, 'You can listen at home and away.');
    if (a.devicesAtOnce > 0) add(true, a.devicesAtOnce === 1 ? 'One device plays at a time.' : a.devicesAtOnce + ' devices can play at once.');
    add(a.offlineCopies, a.offlineCopies ? 'The Octo apps can keep songs for offline.' : 'Offline copies are off.');
    add(a.downloadFiles, a.downloadFiles ? 'You can download song files.' : 'Song files stream only; downloads are off.');
    add(a.share, a.share ? 'You can make share links.' : 'Share links are off.');
    add(a.familyPlaylistsEdit, a.familyPlaylistsEdit ? 'You can add to family playlists.' : 'Family playlists are to listen to.');
    if (a.cleanOnly) add(true, 'Only clean songs play.');
    return el('ul', { class: 'fam-lines' }, lines);
  }

  // ── Building blocks on the dashboard's classes ───────────────────────────────────────
  function pageHeader(icon, title, desc, actions) {
    return el('header', { class: 'page-header' },
      el('span', { class: 'page-icon', 'aria-hidden': 'true' }, F.icon(icon)),
      el('div', null, el('h1', { tabindex: '-1' }, title), desc ? el('p', null, desc) : null),
      actions ? el('div', { class: 'fam-head-actions' }, actions) : null);
  }

  // A glass card with an optional title, a line under it and something on the right.
  function card(title, desc, side) {
    var node = el('section', { class: 'info-card fam-card' });
    if (title || side) {
      node.appendChild(el('div', { class: 'fam-card-head' },
        el('div', null, title ? el('h2', { class: 'info-card-title' }, title) : null, desc ? el('p', { class: 'fam-card-desc' }, desc) : null),
        side || null));
    }
    for (var i = 3; i < arguments.length; i++) F.append(node, arguments[i]);
    return node;
  }

  // A glass card of rows, as the dashboard's settings cards are.
  function rowsCard(rows) {
    var node = el('div', { class: 'set-card fam-rows' });
    F.append(node, rows);
    return node;
  }

  // An empty list: what would be here, and the thing to do about it.
  function empty(icon, text, action) {
    return el('div', { class: 'fam-empty' },
      el('span', { class: 'fam-empty-ico', 'aria-hidden': 'true' }, F.icon(icon)),
      el('p', null, text),
      action || null);
  }

  function switchControl(checked, label, onchange) {
    var input = el('input', { type: 'checkbox', checked: checked, 'aria-label': label, onchange: onchange });
    return { input: input, node: el('label', { class: 'switch' }, input, el('span', { class: 'sw-track' }), el('span', { class: 'sw-thumb' })) };
  }

  function segmented(options, value, onPick, label) {
    var group = el('div', { class: 'seg fam-seg', role: 'group', 'aria-label': label });
    options.forEach(function (option) {
      group.appendChild(el('button', {
        type: 'button',
        class: option[0] === value ? 'active' : '',
        'aria-pressed': option[0] === value ? 'true' : 'false',
        onclick: function () {
          Array.prototype.forEach.call(group.children, function (b) { b.setAttribute('aria-pressed', 'false'); b.classList.remove('active'); });
          this.setAttribute('aria-pressed', 'true');
          this.classList.add('active');
          onPick(option[0]);
        }
      }, option[1]));
    });
    return group;
  }

  function setRow(title, desc, control, stack) {
    return el('div', { class: 'set-row' + (stack ? ' stack' : '') },
      el('div', { class: 'set-info' }, el('span', { class: 'set-info-t' }, title), desc ? el('span', { class: 'set-info-d' }, desc) : null),
      control ? el('div', { class: 'set-ctrl' }, control) : null);
  }

  function failed(main, reply) {
    F.clear(main).appendChild(el('p', { class: 'notice notice-error', role: 'alert' }, F.errorOf(reply)));
  }

  function confirmIn(words) {
    return window.confirm(words);
  }

  // ── Navigation ───────────────────────────────────────────────────────────────────────
  var VIEWS_INFO = {
    overview: ['Overview', 'pulse'],
    listening: ['Listening', 'headphones'],
    devices: ['Devices', 'phone'],
    requests: ['Requests', 'tray'],
    saved: ['Saved', 'heart'],
    library: ['My library', 'folder'],
    import: ['Bring your music', 'playlist'],
    ready: ['Ready to play', 'stack'],
    quality: ['Audio quality', 'sliders'],
    account: ['Account', 'key'],
    members: ['Members', 'users'],
    inbox: ['Requests to approve', 'checkCircle'],
    'all-devices': ['All devices', 'plugs'],
    playlists: ['Family playlists', 'playlist'],
    activity: ['Activity', 'drives'],
    'everyone-listening': ['Everyone\u2019s listening', 'headphones']
  };

  function navFor(s) {
    var you = s.managed ? ['overview', 'listening', 'devices', 'requests', 'saved', 'library', 'ready', 'quality', 'account'] : ['overview', 'devices', 'quality'];
    if (s.managed && !s.familyEnabled) you.splice(you.indexOf('listening'), 1);
    if (s.managed && !s.familyEnabled) you.splice(you.indexOf('ready'), 1);
    if (s.managed && s.familyEnabled && s.importPlaylists) you.splice(you.indexOf('library') + 1, 0, 'import');
    var family = [];
    if (s.familyEnabled) {
      if (s.manager) family = ['members', 'inbox', 'all-devices', 'playlists', 'activity', 'everyone-listening'];
      else if (s.approver) family = ['inbox', 'playlists'];
      else if (s.role !== 'Unmanaged') family = ['playlists'];
    } else if (s.owner) {
      family = ['members'];
    }
    return { you: you, family: family };
  }

  function defaultView(s) {
    if (!s.familyEnabled) return s.owner ? 'members' : 'devices';
    return 'overview';
  }

  // Old addresses from before the sidebar still land somewhere sensible.
  var OLD_VIEWS = { me: 'overview', family: 'members', load: 'activity' };

  function currentView() {
    var match = /^#\/([a-z-]+)/.exec(location.hash);
    var view = match ? match[1] : defaultView(session);
    return OLD_VIEWS[view] || view;
  }

  function navItem(view, current) {
    var info = VIEWS_INFO[view];
    var count = view === 'inbox' && session.pending ? el('span', { class: 'sidebar-nav-badge bad' }, String(session.pending)) : null;
    return el('a', {
      class: 'sidebar-nav-item' + (view === current ? ' active' : ''),
      href: '#/' + view,
      'aria-current': view === current ? 'page' : null,
      onclick: closeDrawer
    }, F.icon(info[1]), el('span', null, info[0]), count, count ? el('span', { class: 'visually-hidden' }, ' waiting') : null);
  }

  function openDrawer() {
    document.body.classList.add('fam-drawer-open');
    var current = document.querySelector('.sidebar .sidebar-nav-item.active') || document.querySelector('.sidebar .sidebar-nav-item');
    if (current) current.focus();
  }

  function closeDrawer() {
    document.body.classList.remove('fam-drawer-open');
  }

  document.addEventListener('keydown', function (e) {
    if (e.key === 'Escape' && document.body.classList.contains('fam-drawer-open')) {
      closeDrawer();
      var menu = document.getElementById('fam-menu');
      if (menu) menu.focus();
    }
  });

  function frame(view) {
    var nav = navFor(session);
    var sections = [el('div', { class: 'sidebar-nav-section' },
      el('div', { class: 'sidebar-nav-label' }, 'You'),
      nav.you.map(function (v) { return navItem(v, view); }))];
    if (nav.family.length) {
      sections.push(el('div', { class: 'sidebar-nav-section' },
        el('div', { class: 'sidebar-nav-label' }, 'Family'),
        nav.family.map(function (v) { return navItem(v, view); })));
    }
    if (session.owner) {
      sections.push(el('div', { class: 'sidebar-nav-section' },
        el('div', { class: 'sidebar-nav-label' }, 'Server'),
        el('a', { class: 'sidebar-nav-item', href: dashboardLink('/admin/') }, F.icon('out'), el('span', null, 'Server dashboard'))));
    }
    var main = el('main', { class: 'content', id: 'view' }, el('p', { class: 'state' }, 'Loading'));
    var sidebar = el('aside', { class: 'sidebar', id: 'fam-sidebar', 'aria-label': 'Family page' },
      el('div', { class: 'sidebar-brand' },
        el('img', { src: '/Assets/octo_logo.png', alt: '', class: 'sidebar-logo' }),
        el('div', { class: 'sidebar-brand-text' },
          el('div', { class: 'sidebar-brand-name' }, 'Octo Family'),
          el('div', { class: 'sidebar-brand-tag' }, session.displayName + ' · ' + (ROLE_WORDS[session.role] || session.role)))),
      el('nav', { class: 'sidebar-nav', 'aria-label': 'Sections' }, sections),
      el('div', { class: 'sidebar-footer' },
        el('button', { class: 'btn btn-ghost btn-block', type: 'button', onclick: signOut }, F.icon('signin'), el('span', null, 'Sign out'))));
    var top = el('header', { class: 'fam-topbar' },
      el('button', { class: 'btn btn-ghost btn-icon', id: 'fam-menu', type: 'button', 'aria-label': 'Open the menu', 'aria-controls': 'fam-sidebar', onclick: openDrawer }, F.icon('menu')),
      el('img', { src: '/Assets/octo_logo.png', alt: '', class: 'fam-topbar-logo' }),
      el('span', { class: 'fam-topbar-name' }, 'Octo Family'));
    F.clear(app).appendChild(el('div', { class: 'app fam-app' },
      top,
      el('div', { class: 'fam-scrim', onclick: closeDrawer, 'aria-hidden': 'true' }),
      sidebar,
      main));
    return main;
  }

  async function signOut() {
    await api('POST', '/signout', {});
    session = null;
    location.hash = '';
    renderSignIn();
  }

  // ── Sign in ──────────────────────────────────────────────────────────────────────────
  function renderSignIn(message) {
    var sign = window.OctoSignIn;
    var user = el('input', { id: 'username', name: 'username', autocomplete: 'username', autocapitalize: 'none', autocorrect: 'off', spellcheck: 'false', required: true });
    var pass = el('input', { id: 'password', name: 'password', type: 'password', autocomplete: 'current-password', required: true });
    var error = el('p', { class: 'hz-error', role: 'alert' }, message || '');
    var button = el('button', { class: 'hz-go', type: 'submit' }, 'Sign in');
    var form = el('form', { class: 'hz-form', onsubmit: async function (e) {
      e.preventDefault();
      sign.say(error, '');
      sign.busy(form, button, 'Checking');
      var reply = await api('POST', '/auth', { username: user.value.trim(), password: pass.value });
      if (reply.ok) return start();
      sign.busy(form, button, '');
      if (reply.status === 401) pass.value = '';
      sign.say(error, F.errorOf(reply), reply.status === 401 ? pass : null);
      pass.focus();
    } },
    el('div', { class: 'hz-fields hz-group' },
      F.fieldRow('Username', 'user', user),
      F.fieldRow('Password', 'lock', pass)),
    error,
    button);
    F.clear(app).appendChild(el('div', { class: 'hz' },
      F.scene(),
      el('main', { class: 'hz-stack' },
        el('h1', { class: 'hz-title' }, 'Welcome back'),
        el('p', { class: 'hz-sub' }, 'Sign in to Octo Family at ' + location.host),
        form,
        el('p', { class: 'hz-help' }, el('strong', null, 'Forgot your password?'), ' Ask whoever runs this server for a new sign-in link.'),
        el('p', { class: 'hz-help' }, 'Members use the password from their invite link. The owner uses the server admin sign-in.'))));
    user.focus();
  }

  // ── You: Overview ────────────────────────────────────────────────────────────────────
  function nextStep(icon, title, desc, action) {
    return el('section', { class: 'callout fam-next' },
      el('span', { class: 'page-icon fam-next-ico', 'aria-hidden': 'true' }, F.icon(icon)),
      el('div', { class: 'fam-next-text' }, el('div', { class: 'callout-title' }, title), el('p', null, desc)),
      el('div', { class: 'fam-next-act' }, action));
  }

  var START_HIDDEN = 'octo.family.startHidden.';

  function startHidden(username) {
    try {
      return window.localStorage.getItem(START_HIDDEN + username) === '1';
    } catch (e) {
      return false;
    }
  }

  function hideStart(username) {
    try {
      window.localStorage.setItem(START_HIDDEN + username, '1');
      return true;
    } catch (e) {
      return false;
    }
  }

  function gettingStarted(me, devices, hidden) {
    if (!me.managed || me.role === 'Owner' || hidden) return null;
    var owner = String(me.ownerName || '').trim();
    var items = [{ id: 'joined', done: true, title: owner ? 'You’re in ' + owner + '’s family' : 'You’re in the family' }];
    if (session.familyEnabled && me.abilities && me.abilities.importPlaylists) {
      var left = me.listsImported > 0 ? Number(me.songsWaiting) || 0 : 0;
      items.push(left > 0
        ? { id: 'music', done: false, title: grouped(left) + (left === 1 ? ' song can’t play yet' : ' songs can’t play yet'), desc: cleanOnly(me) ? 'Keep copies, or ask ' + (owner || 'the owner') + '.' : 'Turn on Play from the web, or keep copies.', action: 'Bring my music', href: '#/import' }
        : { id: 'music', done: me.listsImported > 0, title: 'Bring your music', desc: 'Playlists and liked songs from Apple Music, Spotify and more.', action: 'Bring my music', href: '#/import' });
    }
    items.push({ id: 'devices', done: devices.length >= 1, title: 'Get the Octo app', desc: 'Sign in with your username and password.', action: 'Get Octo', href: '#/account?get' });
    var current = items.filter(function (item) { return !item.done; })[0];
    return current ? { items: items, current: current, collapsed: current.id === 'devices' } : null;
  }

  function startCard(start, username) {
    var hide = function () {
      hideStart(username);
      route();
    };
    if (start.collapsed) {
      return el('section', { class: 'callout fam-start-line' },
        el('a', { class: 'fam-start-link', href: start.current.href }, F.icon('phone'), el('span', null, start.current.title)),
        el('button', { class: 'btn btn-ghost btn-icon', type: 'button', 'aria-label': 'Hide these steps', onclick: hide }, F.icon('x')));
    }
    return el('section', { class: 'callout fam-start', 'aria-labelledby': 'fam-start-title' },
      el('div', { class: 'fam-start-head' },
        el('h2', { class: 'callout-title', id: 'fam-start-title' }, 'Getting started'),
        el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: hide }, 'Hide these steps')),
      el('ol', { class: 'fam-start-list' }, start.items.map(function (item) {
        var on = item === start.current;
        return el('li', { class: 'fam-start-item' + (item.done ? ' done' : '') + (on ? ' current' : ''), 'aria-current': on ? 'step' : null },
          el('span', { class: 'fam-start-mark', 'aria-hidden': 'true' }, item.done ? F.icon('check') : null),
          el('div', { class: 'fam-start-text' },
            el('div', { class: 'fam-start-title' }, item.done ? el('span', { class: 'visually-hidden' }, 'Done: ') : null, item.title),
            on ? el('p', null, item.desc) : null),
          on ? el('a', { class: 'btn btn-sm btn-primary', href: item.href }, item.action) : null);
      })));
  }

  async function viewOverview(main) {
    if (!session.managed) return session.manager ? viewFamilyOverview(main) : viewGuestOverview(main);
    var replies = await Promise.all([api('GET', '/me'), api('GET', '/me/devices'), api('GET', '/me/requests'), api('GET', '/me/login')]);
    if (!replies[0].ok) return failed(main, replies[0]);
    var me = replies[0].data;
    session.outsideMusic = me.outsideMusic;
    var a = me.abilities;
    var devices = replies[1].ok ? replies[1].data : [];
    var requests = replies[2].ok ? replies[2].data : [];
    var login = replies[3].ok ? replies[3].data : null;
    var limit = a.storageLimitGb > 0 ? a.storageLimitGb * 1e9 : 0;
    var playing = devices.filter(function (d) { return d.playing; });

    // One next step, the most useful first.
    var ready = requests.filter(function (r) { return r.state === 'Done'; })[0];
    var waiting = requests.filter(function (r) { return r.state === 'Pending'; });
    var start = gettingStarted(me, devices, startHidden(session.username));
    var next;
    if (!devices.length) {
      next = start ? startCard(start, session.username) : nextStep('phone', 'Sign in on your first app', 'Use your login below in Octo or any Subsonic app. Each device shows up here once it signs in.',
        el('a', { class: 'btn', href: '#/account' }, F.icon('key'), 'Your login'));
    } else if (ready) {
      next = nextStep('checkCircle', 'Your request for ' + (ready.title || 'a song') + ' is ready', 'It is in your library now, on every device.',
        el('a', { class: 'btn', href: '#/requests' }, 'See your requests'));
    } else if (waiting.length) {
      next = nextStep('clock', waiting.length === 1 ? 'One request is waiting for approval' : waiting.length + ' requests are waiting for approval', 'You hear back when they are decided.',
        el('a', { class: 'btn', href: '#/requests' }, 'See your requests'));
    } else if (limit > 0 && me.storageUsedBytes >= limit) {
      next = nextStep('warning', 'Your library is full', 'New songs become requests until there is room. Remove songs you no longer play.',
        el('a', { class: 'btn', href: '#/library' }, 'Open my library'));
    } else {
      next = start ? startCard(start, session.username) : nextStep('heart', 'You are all set', 'Heart songs in your app, and they show up here.',
        el('a', { class: 'btn', href: '#/saved' }, 'Open saved songs'));
    }

    var counts = {};
    requests.forEach(function (r) { counts[r.state] = (counts[r.state] || 0) + 1; });
    var statusBadges = Object.keys(counts).map(function (state) {
      var words = STATE_WORDS[state] || [state, ''];
      return badge(counts[state] + ' ' + words[0].toLowerCase(), words[1]);
    });

    var nowPlaying = playing.length
      ? el('ul', { class: 'fam-list' }, playing.map(function (d) {
        return el('li', { class: 'fam-row' },
          el('span', { class: 'fam-row-ico', 'aria-hidden': 'true' }, F.icon('radio')),
          el('div', { class: 'fam-row-main' },
            el('div', { class: 'fam-row-title' }, d.playing.title),
            el('div', { class: 'fam-row-meta' }, [d.playing.artist, d.name || d.app].filter(Boolean).join(' · '))),
          placeBadge(d.place));
      }))
      : el('p', { class: 'fam-quiet' }, 'Nothing is playing right now.');

    F.clear(main);
    F.append(main, [
      pageHeader('pulse', 'Hi, ' + me.displayName, 'Your plan is ' + (ROLE_WORDS[me.role] || me.role) + '. Your space, your requests and what is playing, at a glance.'),
      next,
      el('div', { class: 'fam-grid three' },
        card('Your space', a.musicGoesTo === 'Shared' ? 'New songs go to the shared library.' : 'Songs added for you.', null, meter(me.storageUsedBytes, limit, 'Your library'),
          limit > 0 && me.storageUsedBytes >= limit ? el('p', { class: 'fam-help fam-gap' }, 'Full, so new songs become requests.') : null),
        card('Requests this week', a.addToLibrary === 'SaveOnly' ? outsideWords('requests') || 'Your plan saves songs without asking for copies.' : 'Copies you asked for.', null,
          a.addToLibrary !== 'SaveOnly' ? countMeter(me.requestsThisWeek, a.weeklyRequestLimit, 'This week') : null,
          statusBadges.length ? el('div', { class: 'fam-badges fam-gap' }, statusBadges) : null),
        card('Playing now', devices.length + (devices.length === 1 ? ' device' : ' devices') + ' signed in.', null, nowPlaying)),
      el('div', { class: 'fam-grid two' },
        login ? loginCard(login) : null,
        card('What your plan allows', 'Set by whoever runs the family.', null, planLines(a)))
    ]);
  }

  // The owner's (and any manager outside the family's) overview: who is playing, what is
  // waiting, what is new, everyone's space, the outside address, and one next step.
  async function viewFamilyOverview(main) {
    var replies = await Promise.all([api('GET', '/members'), api('GET', '/devices'), api('GET', '/requests?state=Pending'), api('GET', '/load')]);
    if (!replies[0].ok) return failed(main, replies[0]);
    var members = replies[0].data;
    var devices = replies[1].ok ? replies[1].data : [];
    var waiting = replies[2].ok ? replies[2].data : [];
    var streams = replies[3].ok ? replies[3].data.streams : [];
    var byUser = {};
    members.forEach(function (m) { byUser[m.username.toLowerCase()] = m; });
    var nameOf = function (user) {
      var m = byUser[String(user || '').toLowerCase()];
      return m ? m.displayName : user;
    };
    var weekAgo = Date.now() - 7 * 24 * 3600 * 1000;
    var fresh = devices.filter(function (d) { return byUser[d.username.toLowerCase()] && Date.parse(d.firstSeen) > weekAgo; })
      .sort(function (a, b) { return Date.parse(b.firstSeen) - Date.parse(a.firstSeen); });
    var notJoined = members.filter(function (m) { return !m.joined; });
    var needsPassword = members.filter(function (m) { return m.needsPassword; });

    var approveAll = el('button', { class: 'btn btn-sm btn-primary', type: 'button', onclick: async function () {
      if (!confirmIn('Approve all ' + waiting.length + (waiting.length === 1 ? ' request' : ' requests') + '? Each one starts fetching its song.')) return;
      approveAll.disabled = true;
      var failures = 0;
      for (var i = 0; i < waiting.length; i++) {
        var r = await api('POST', '/requests/' + encodeURIComponent(waiting[i].id) + '/approve', { note: '' });
        if (!r.ok) failures++;
      }
      session.pending = failures;
      F.toast(failures ? failures + ' could not be approved. See Requests to approve.' : 'All approved', failures > 0);
      route();
    } }, F.icon('check'), 'Approve all');

    var next;
    if (!members.length) {
      next = nextStep('users', 'Add your first member', 'They get a link to set their password, then add their own devices.',
        el('button', { class: 'btn btn-primary', type: 'button', onclick: addMemberSheet }, F.icon('plus'), 'Add someone'));
    } else if (needsPassword.length) {
      next = nextStep('key', needsPassword[0].displayName + ' needs a new password', 'Their password no longer works, so their apps cannot sign in. Reset it to send them a link to choose a new one.',
        el('button', { class: 'btn btn-primary', type: 'button', onclick: function () { resetPassword(needsPassword[0]); } }, F.icon('key'), 'Reset password'));
    } else if (waiting.length) {
      next = nextStep('checkCircle', waiting.length === 1 ? 'One request is waiting for you' : waiting.length + ' requests are waiting for you',
        'Approve them all here, or one at a time with a note.', el('a', { class: 'btn', href: '#/inbox' }, 'Review requests'));
    } else if (!session.publicUrl) {
      next = nextStep('globe', 'Set your outside address', 'Then invite links and everyone’s apps work away from home too.',
        el('a', { class: 'btn', href: dashboardLink(OUTSIDE_ADDRESS) }, F.icon('out'), 'Set it on Music server'));
    } else if (notJoined.length) {
      next = nextStep('send', notJoined[0].displayName + ' has not joined yet', 'Send their link again, or show them the QR code.',
        el('button', { class: 'btn', type: 'button', onclick: function () { inviteDialog(notJoined[0], null); } }, 'Send their link'));
    } else {
      next = nextStep('heart', 'Everything is running', 'Everyone has joined and nothing is waiting for you.',
        el('button', { class: 'btn', type: 'button', onclick: addMemberSheet }, F.icon('plus'), 'Add someone'));
    }

    var playing = streams.length
      ? el('ul', { class: 'fam-list' }, streams.map(function (s) {
        return el('li', { class: 'fam-row' },
          F.avatar(nameOf(s.username)),
          el('div', { class: 'fam-row-main' },
            el('div', { class: 'fam-row-title' }, nameOf(s.username)),
            el('div', { class: 'fam-row-meta' }, [s.songTitle || 'A song', s.device].filter(Boolean).join(' · '))),
          placeBadge(s.place));
      }))
      : empty('radio', 'Nobody is playing right now.');

    var requestList = waiting.length
      ? el('div', null,
        el('ul', { class: 'fam-list' }, waiting.slice(0, 4).map(function (r) {
          return el('li', { class: 'fam-row' },
            cover(r.coverArt, r.title),
            el('div', { class: 'fam-row-main' },
              el('div', { class: 'fam-row-title' }, r.title || r.target),
              el('div', { class: 'fam-row-meta' }, (r.displayName || nameOf(r.username)) + ' · ' + F.ago(r.created))));
        })),
        el('div', { class: 'fam-actions' }, approveAll, el('a', { class: 'btn btn-sm btn-ghost', href: '#/inbox' }, waiting.length > 4 ? 'See all ' + waiting.length : 'Review one by one')))
      : empty('checkCircle', 'Nothing is waiting for you.');

    var newDevices = fresh.length
      ? el('ul', { class: 'fam-list' }, fresh.slice(0, 5).map(function (d) {
        return el('li', { class: 'fam-row' },
          el('span', { class: 'fam-row-ico', 'aria-hidden': 'true' }, F.icon('phone')),
          el('div', { class: 'fam-row-main' },
            el('div', { class: 'fam-row-title' }, deviceTitle(d)),
            el('div', { class: 'fam-row-meta' }, nameOf(d.username) + ' · first seen ' + F.ago(d.firstSeen).toLowerCase())));
      }))
      : empty('phone', 'No new devices this week. Devices show up as they sign in.');

    var storage = members.length
      ? el('div', { class: 'fam-storage' }, members.map(function (m) {
        return meter(m.storageUsedBytes, m.storageLimitGb > 0 ? m.storageLimitGb * 1e9 : 0, m.displayName);
      }))
      : empty('folder', 'Each member’s own library shows here.');

    var address = session.publicUrl
      ? card('Outside address', null, null,
        el('p', { class: 'fam-where-uses' }, F.icon('globe'), el('span', null, 'Links work anywhere at ', el('code', null, session.publicUrl))),
        el('div', { class: 'fam-actions' }, el('a', { class: 'btn btn-sm btn-ghost', href: dashboardLink(OUTSIDE_ADDRESS) }, F.icon('out'), 'Change it on Music server')))
      : addressNotice(function () { route(); });

    F.clear(main);
    F.append(main, [
      pageHeader('pulse', 'Overview', 'Your family at a glance: who is playing, what is waiting for you, and what is new.',
        el('button', { class: 'btn btn-primary', type: 'button', onclick: addMemberSheet }, F.icon('plus'), 'Add someone')),
      next,
      el('div', { class: 'fam-grid two' },
        card('Playing now', streams.length ? streams.length + (streams.length === 1 ? ' stream' : ' streams') + ' right now.' : 'By member, with their device.', null, playing),
        card('Requests waiting', waiting.length ? 'Copies family members asked for.' : 'Copies family members ask for wait here.', null, requestList)),
      el('div', { class: 'fam-grid two' },
        card('New devices', 'First seen in the last 7 days.', null, newDevices),
        card('Storage', 'Each member’s own library.', null, storage)),
      address
    ]);
  }

  // Someone outside the family: the apps Octo has seen them use, and their audio quality.
  async function viewGuestOverview(main) {
    var reply = await api('GET', '/me/devices');
    var devices = reply.ok ? reply.data : [];
    F.clear(main);
    F.append(main, [
      pageHeader('pulse', 'Hi, ' + session.displayName, 'Your account is not in the family, but your audio quality is yours to choose.'),
      nextStep('sliders', 'Choose your audio quality', 'What Octo sends your devices, at home and away.', el('a', { class: 'btn', href: '#/quality' }, 'Open audio quality')),
      card('Your devices', devices.length + (devices.length === 1 ? ' app seen.' : ' apps seen.'), null,
        devices.length ? el('ul', { class: 'fam-list' }, devices.slice(0, 5).map(function (d) { return deviceRow(d, {}); }))
          : empty('phone', 'Octo has not seen a device of yours yet.'))
    ]);
  }

  // ── You: Devices ─────────────────────────────────────────────────────────────────────
  function deviceTitle(device) {
    return device.name || device.app || 'An app';
  }

  // One device: its name, app, when it was last seen, where and what it plays. `options.quality`
  // adds the quality choice; `options.forget` (the route to DELETE it at) adds Remove from list.
  function deviceRow(device, options) {
    options = options || {};
    var playing = device.playing ? el('div', { class: 'fam-row-meta fam-playing' }, F.icon('radio'), el('span', null, 'Playing ', el('strong', null, device.playing.title), device.playing.artist ? ' by ' + device.playing.artist : '')) : null;
    var side = el('div', { class: 'fam-row-side' });
    if (options.quality) {
      var select = el('select', { class: 'set-input fam-select', 'aria-label': 'Quality for ' + deviceTitle(device), onchange: async function () {
        var reply = await api('PUT', '/me/devices/' + encodeURIComponent(device.id), { quality: select.value });
        if (!reply.ok) return F.toast(F.errorOf(reply), true);
        F.toast(select.value === 'Account' ? 'Follows your audio quality' : 'The app decides');
      } },
      el('option', { value: 'Account' }, 'Use my audio quality'),
      el('option', { value: 'App' }, 'Let this app decide'));
      select.value = device.quality || 'Account';
      side.appendChild(select);
    }
    if (options.forget) {
      side.appendChild(el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: async function () {
        if (!confirmIn('Remove ' + deviceTitle(device) + ' from the list? It shows up again the next time it signs in. To stop it signing in, change the password.')) return;
        var reply = await api('DELETE', options.forget + encodeURIComponent(device.id));
        if (!reply.ok) return F.toast(F.errorOf(reply), true);
        F.toast('Removed from the list');
        if (options.after) options.after();
      } }, 'Remove from list'));
    }
    var web = /browser|navidrome/i.test(device.app || '') || /browser/i.test(device.name || '');
    return el('li', { class: 'fam-row stack' },
      el('span', { class: 'fam-row-ico', 'aria-hidden': 'true' }, F.icon(web ? 'globe' : 'phone')),
      el('div', { class: 'fam-row-main' },
        el('div', { class: 'fam-row-title' }, deviceTitle(device)),
        el('div', { class: 'fam-row-meta' },
          [options.owner ? device.username : null, device.name ? device.app : null, F.ago(device.lastSeen)].filter(Boolean).join(' · ')),
        el('div', { class: 'fam-badges' }, placeBadge(device.place), device.quality === 'App' ? badge('App decides') : null),
        playing),
      side);
  }

  // Sign out everywhere: a new password, which every app then needs.
  function signOutEverywhere() {
    location.hash = '#/account?password';
  }

  async function viewDevices(main) {
    var reply = await api('GET', '/me/devices');
    if (!reply.ok) return failed(main, reply);
    var devices = reply.data;
    var list = el('ul', { class: 'fam-list' });
    devices.forEach(function (d) {
      list.appendChild(deviceRow(d, { quality: true, forget: '/me/devices/', after: function () { viewDevices(main); } }));
    });
    var everywhere = session.managed
      ? el('button', { class: 'btn', type: 'button', onclick: signOutEverywhere }, F.icon('signin'), 'Sign out everywhere')
      : null;
    F.clear(main);
    F.append(main, [
      pageHeader('phone', 'Devices', session.managed
        ? 'Every app that signed in with your login: where it was last seen and what it plays. Octo adds them as they sign in.'
        : 'The apps Octo has seen you use. Choose how each picks its audio quality.', everywhere),
      card(null, null, null, devices.length ? list : empty('phone',
        session.managed ? 'No devices yet. Sign in on any app with your login, and it shows up here.' : 'Octo has not seen a device of yours yet. Play something in any app and it shows up here.',
        session.managed ? el('a', { class: 'btn btn-primary', href: '#/account' }, F.icon('key'), 'Your login') : null)),
      session.managed ? el('p', { class: 'fam-help fam-gap' }, 'Remove from list only tidies the list. To sign every device out, change your password: each app then needs the new one.') : null
    ]);
  }

  // ── You: library, saved, requests ────────────────────────────────────────────────────
  function cover(id, words) {
    var tile = el('div', { class: 'fam-cover', 'aria-hidden': 'true' }, F.initials(words));
    if (id) {
      var img = el('img', { class: 'fam-cover', alt: '', loading: 'lazy', src: '/api/family/cover/' + encodeURIComponent(id) + '?size=96' });
      img.addEventListener('error', function () { img.replaceWith(tile); });
      return img;
    }
    return tile;
  }

  async function viewLibrary(main) {
    var offset = 0;
    var size = 100;
    var list = el('ul', { class: 'fam-list' });
    var more = el('button', { class: 'btn', type: 'button', hidden: true }, 'Show more');
    var summary = el('div');
    var body = el('div', { class: 'fam-gap' }, list);
    var load = async function () {
      var reply = await api('GET', '/me/library?offset=' + offset + '&size=' + size);
      if (!reply.ok) return failed(main, reply);
      var page = reply.data;
      F.clear(summary).appendChild(meter(page.usedBytes, page.limitBytes, page.total + (page.total === 1 ? ' song' : ' songs')));
      if (!page.total) {
        F.clear(body).appendChild(empty('folder', 'Nothing here yet. Songs added for you, and copies you asked for, land in your library.',
          el('a', { class: 'btn', href: '#/saved' }, 'Open saved songs')));
      }
      page.songs.forEach(function (song) {
        var row = el('li', { class: 'fam-row stack' },
          cover(song.coverArt || song.id, song.title),
          el('div', { class: 'fam-row-main' },
            el('div', { class: 'fam-row-title' }, song.title),
            el('div', { class: 'fam-row-meta' }, [song.artist, song.album, F.bytes(song.size)].filter(Boolean).join(' · '))),
          el('div', { class: 'fam-row-side' }, el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: async function () {
            if (!confirmIn('Remove ' + song.title + ' from your library? It frees its space, and you can ask for it again later.')) return;
            var r = await api('DELETE', '/me/library/' + encodeURIComponent(song.id));
            if (!r.ok) return F.toast(F.errorOf(r), true);
            row.remove();
            F.toast('Removed from your library');
          } }, 'Remove')));
        list.appendChild(row);
      });
      offset += page.songs.length;
      more.hidden = offset >= page.total;
    };
    more.addEventListener('click', load);
    F.clear(main);
    F.append(main, [
      pageHeader('folder', 'My library', 'Songs added for you, and how much of your space they take. Remove what you no longer play.'),
      card(null, null, null, summary, body, el('div', { class: 'fam-actions' }, more))
    ]);
    await load();
  }

  async function viewSaved(main) {
    var reply = await api('GET', '/me/saved');
    if (!reply.ok) return failed(main, reply);
    var mayAsk = session.abilities && session.abilities.addToLibrary !== 'SaveOnly';
    var hidden = outsideWords('saved');
    var songs = el('ul', { class: 'fam-list' });
    var saved = reply.data;
    saved.songs.forEach(function (song) {
      var row = el('li', { class: 'fam-row stack' },
        cover(song.coverArt, song.title),
        el('div', { class: 'fam-row-main' },
          el('div', { class: 'fam-row-title' }, song.title),
          el('div', { class: 'fam-row-meta' }, [song.artist, song.album].filter(Boolean).join(' · '))),
        el('div', { class: 'fam-row-side' },
          mayAsk ? el('button', { class: 'btn btn-sm btn-primary', type: 'button', onclick: function () { askSheet(song); } }, 'Ask for a copy') : null,
          el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: async function () {
            var r = await api('DELETE', '/me/saved/' + encodeURIComponent(song.id));
            if (!r.ok) return F.toast(F.errorOf(r), true);
            row.remove();
            F.toast('Removed');
          } }, 'Remove')));
      songs.appendChild(row);
    });
    saved.albums.forEach(function (album) {
      var row = el('li', { class: 'fam-row stack' },
        cover(album.coverArt, album.name),
        el('div', { class: 'fam-row-main' },
          el('div', { class: 'fam-row-title' }, album.name),
          el('div', { class: 'fam-row-meta' }, ['Album', album.artist, album.songCount ? album.songCount + ' songs' : null].filter(Boolean).join(' · '))),
        el('div', { class: 'fam-row-side' }, el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: async function () {
          var r = await api('DELETE', '/me/saved/' + encodeURIComponent(album.id));
          if (!r.ok) return F.toast(F.errorOf(r), true);
          row.remove();
        } }, 'Remove')));
      songs.appendChild(row);
    });
    F.clear(main);
    F.append(main, [
      pageHeader('heart', 'Saved', 'Songs and albums you hearted from outside the library.' + (hidden ? '' : ' They play from where Octo found them' + (mayAsk ? ', and you can ask for a copy of your own.' : '.'))),
      card(null, null, null, hidden ? empty('heart', hidden) : saved.songs.length || saved.albums.length ? songs
        : empty('heart', 'Nothing saved yet. Heart a song Octo found outside the library, in any app, and it shows up here.'))
    ]);
  }

  // ── You: Import ──────────────────────────────────────────────────────────────────────
  // Only TuneMyMusic's own https pages are opened from the guide.
  function exportUrl(url) {
    try {
      var parsed = new URL(url);
      return parsed.protocol === 'https:' && (parsed.hostname === 'tunemymusic.com' || parsed.hostname === 'www.tunemymusic.com') ? parsed.href : null;
    } catch (e) {
      return null;
    }
  }

  function approvalLine(approval, web) {
    return fill(web ? IMPORT_WORDS.card.sent : IMPORT_WORDS.card.sentNoWeb, { approver: (approval && approval.by) || 'The owner' });
  }

  function importGuide(service) {
    var words = { name: service.name, tile: String(service.tile || '').trim() || service.name };
    return {
      title: fill(IMPORT_GUIDE.title, words),
      line: IMPORT_GUIDE.line,
      steps: IMPORT_GUIDE.steps.map(function (step) { return fill(step, words); }),
      back: IMPORT_GUIDE.back,
      open: IMPORT_GUIDE.open,
      notNow: IMPORT_GUIDE.notNow
    };
  }

  function headsUp(service, onOpen) {
    var guide = importGuide(service);
    var open = el('a', { class: 'btn btn-primary', href: exportUrl(service.exportUrl), target: '_blank', rel: 'noopener noreferrer', onclick: function () {
      F.closeSheet();
      onOpen(service);
    } }, F.icon('out'), el('span', null, guide.open));
    F.openSheet([F.sprite('b-svc-' + service.id, 'imp-guide-mark'), guide.title], el('div', { class: 'fam-form' },
      el('ol', { class: 'fam-steps' }, guide.steps.map(function (step) { return el('li', null, step); })),
      el('p', { class: 'fam-help' }, guide.back)),
    { sub: guide.line, foot: [el('button', { class: 'btn btn-ghost', type: 'button', onclick: F.closeSheet }, guide.notNow), open] });
    open.focus();
  }

  function countsLine(list) {
    var c = IMPORT_WORDS.counts;
    var onServer = (list.have || 0) + (list.done || 0);
    var web = (list.missing || 0) + (list.notFound || 0);
    var keeping = (list.queued || 0) + (list.downloading || 0);
    if (list.total > 0 && onServer >= list.total) return fill(c.all, { total: grouped(list.total) });
    var parts = list.streamWithoutDownloading
      ? [fill(c.streaming, { onServer: grouped(onServer) }), web > 0 ? fill(c.web, { web: grouped(web) }) : null]
      : [fill(c.notStreaming, { onServer: grouped(onServer), total: grouped(list.total) }), list.missing > 0 ? fill(c.notHere, { notHere: grouped(list.missing) }) : null];
    parts.push(keeping > 0 ? fill(c.keeping, { keeping: grouped(keeping) }) : null);
    parts.push(!list.streamWithoutDownloading && list.notFound > 0 ? fill(c.noCopy, { notFound: grouped(list.notFound) }) : null);
    return parts.filter(Boolean).join(c.separator);
  }

  function keepState(data, me) {
    var t = data.totals;
    if (!t) return null;
    var w = IMPORT_WORDS.card;
    var trickle = data.trickle || {};
    var toKeep = t.keepable || 0;
    var saving = t.saving || 0;
    var kept = trickle.done || 0;
    var owner = String(me.ownerName || '').trim() || 'the owner';
    var by = data.approval && data.approval.by;
    if (!toKeep && !saving) {
      var keeping = (data.lists || []).some(function (list) { return list.getMissing; });
      if (!keeping) return null;
      var onServer = grouped(t.onServer);
      return { kind: 'done', line: t.noCopy > 0 ? fill(w.done, { onServer: onServer, noCopy: grouped(t.noCopy) }) : fill(w.doneAll, { onServer: onServer }) };
    }
    if (me.outsideMusic === 'Off') return { kind: 'off', line: OUTSIDE_WORDS.Off.plan };
    if (me.outsideMusic === 'StreamOnly') return cleanOnly(me) ? null : { kind: 'off', line: w.streamOnly };
    if (me.abilities && me.abilities.addToLibrary === 'SaveOnly') return null;
    if (!(trickle.perHour > 0)) return { kind: 'off', line: (cleanOnly(me) ? w.keepingOffNoWeb : w.keepingOff) + ' ' + fill(w.keepingOffAsk, { owner: owner }) };
    if (saving) {
      var paused = trickle.state === 'paused';
      var left = t.etaHoursLeft != null && !paused ? IMPORT_WORDS.counts.separator + fill(w.progressEta, { eta: etaWords(t.etaHoursLeft) }) : '';
      var quiet = !trickle.state || trickle.state === 'running' || trickle.state === 'idle';
      return { kind: 'progress', line: fill(w.progress, { saving: grouped(saving) }) + left, status: quiet ? '' : trickle.label || '', done: kept, of: kept + saving, paused: paused };
    }
    if (t.destination === 'own' && t.spaceLimitBytes > 0 && t.spaceUsedBytes >= t.spaceLimitBytes) {
      return { kind: 'full', line: fill(w.full, { used: F.bytes(t.spaceUsedBytes), limit: F.bytes(t.spaceLimitBytes), owner: owner }) };
    }
    if (data.approval && data.approval.needed) {
      if (data.approval.askedUtc) {
        var day = new Date(data.approval.askedUtc).toLocaleDateString('en-US', { month: 'long', day: 'numeric' });
        return { kind: 'asked', line: fill(w.asked, { approver: by || 'the owner', date: day }) };
      }
      return { kind: 'approval', line: fill(w.approval, { approver: by || 'The owner' }), ask: fill(w.ask, { approver: by || 'the owner' }) };
    }
    var where = t.destination === 'shared' ? w.shared
      : t.spaceLimitBytes > 0 ? fill(w.own, { used: F.bytes(t.spaceUsedBytes), limit: F.bytes(t.spaceLimitBytes), roomFor: grouped(t.roomFor) })
        : w.ownNoLimit;
    var eta = t.etaHoursIfAll != null ? fill(w.eta, { perHour: grouped(trickle.perHour), eta: etaWords(t.etaHoursIfAll) }) : '';
    return { kind: 'ready', line: [where, eta].filter(Boolean).join(' '), keepAll: fill(w.keepAll, { n: grouped(toKeep) }) };
  }

  function keepCard(state, act) {
    var w = IMPORT_WORDS.card;
    var button = function (kind, words, look) {
      return el('button', { class: 'btn' + (look ? ' ' + look : ''), type: 'button', onclick: function () { act(kind, this); } }, words);
    };
    var buttons = state.kind === 'ready' ? [button('keep', state.keepAll, 'btn-primary'), button('pick', w.pickLists, 'btn-ghost')]
      : state.kind === 'approval' ? [button('keep', state.ask, 'btn-primary')]
        : state.kind === 'progress' ? [button(state.paused ? 'resume' : 'pause', state.paused ? w.resume : w.pause, ''), button('stop', w.stop, 'btn-ghost')]
          : [];
    var pct = state.of > 0 ? Math.round((state.done / state.of) * 100) : 0;
    var node = card(w.title, null, null,
      el('p', { class: 'imp-keep-line', role: 'status' }, state.line),
      state.status ? el('div', { class: 'fam-badges' }, badge(state.status, 'warn')) : null,
      state.kind === 'progress' ? el('div', { class: 'fam-bar', role: 'progressbar', 'aria-label': w.title, 'aria-valuemin': 0, 'aria-valuemax': 100, 'aria-valuenow': pct }, el('span', { style: 'width:' + pct + '%' })) : null,
      buttons.length ? el('div', { class: 'fam-actions' }, buttons) : null);
    node.classList.add('imp-keep');
    return node;
  }

  async function viewImport(main) {
    var replies = await Promise.all([api('GET', '/me/imports'), api('GET', '/me')]);
    if (!replies[0].ok) return failed(main, replies[0]);
    var data = replies[0].data;
    var me = replies[1].ok ? replies[1].data : {};
    if (me.outsideMusic) session.outsideMusic = me.outsideMusic;
    var services = (data.services || []).filter(function (s) { return exportUrl(s.exportUrl); });
    var picked = null;

    var grid = el('div', { class: 'imp-svc-grid', role: 'group', 'aria-label': 'Where is your music now?' });
    function drawServices() {
      F.clear(grid);
      services.forEach(function (service) {
        var on = picked === service.id;
        grid.appendChild(el('button', {
          type: 'button',
          class: 'imp-svc' + (on ? ' selected' : ''),
          'aria-haspopup': 'dialog',
          'aria-current': on ? 'true' : null,
          onclick: function () { headsUp(service, opened); }
        },
        el('span', { class: 'imp-svc-check', 'aria-hidden': 'true' }, F.icon('check')),
        F.sprite('b-svc-' + service.id, 'imp-svc-mark'),
        el('span', { class: 'imp-svc-name' }, service.name)));
      });
    }
    function opened(service) {
      picked = service.id;
      drawServices();
      file.focus();
    }
    drawServices();

    var notice = el('p', { class: 'notice', role: 'status', hidden: true });
    var keepSlot = el('div', { class: 'imp-keep-slot' });

    async function reload() {
      var again = await api('GET', '/me/imports');
      if (!again.ok) return;
      data = again.data;
      drawKeep();
      drawLists(data.lists || []);
    }

    async function added(answer) {
      F.toast(answer.message || 'Your list is in');
      await reload();
    }

    var file = el('input', { class: 'set-input', type: 'file', id: 'fam-imp-file', accept: '.csv,.txt,.json,.zip,text/csv,text/plain,application/json,application/zip' });
    var upload = el('button', { class: 'btn btn-primary btn-block fam-big', type: 'button', onclick: async function () {
      var chosen = file.files && file.files[0];
      if (!chosen) return F.toast('Choose a file first.', true);
      var form = new FormData();
      form.append('file', chosen, chosen.name);
      upload.disabled = true;
      upload.textContent = 'Reading the file';
      var res = null;
      var answer = {};
      try {
        res = await fetch('/api/family/me/imports/file', { method: 'POST', credentials: 'same-origin', headers: { 'X-Octo-Family': '1' }, body: form });
        answer = await res.json().catch(function () { return {}; });
      } catch (e) {
        answer = { error: 'Octo did not answer. Check your connection and try again.' };
      }
      upload.disabled = false;
      upload.textContent = 'Upload the file';
      if (!res || !res.ok) return F.toast(answer.message || answer.error || 'Octo could not read that file.', true);
      file.value = '';
      added(answer);
    } }, 'Upload the file');

    var name = el('input', { class: 'set-input', type: 'text', id: 'fam-imp-name', autocomplete: 'off', placeholder: 'Pasted list' });
    var text = el('textarea', { class: 'set-input imp-paste-box', id: 'fam-imp-text', rows: '6', spellcheck: 'false', placeholder: 'Massive Attack - Teardrop' });
    var paste = el('button', { class: 'btn btn-block fam-big', type: 'button', onclick: async function () {
      if (!text.value.trim()) return F.toast('Paste a list first.', true);
      paste.disabled = true;
      var r = await api('POST', '/me/imports/text', { name: name.value.trim(), text: text.value });
      paste.disabled = false;
      if (!r.ok) return F.toast((r.data && r.data.message) || F.errorOf(r), true);
      text.value = '';
      name.value = '';
      added(r.data);
    } }, 'Add the list');

    var lists = el('ul', { class: 'fam-list' });
    var listsCard = card('Your lists', 'What Octo has of each list you brought in.', null, lists);

    function mayKeep() {
      return me.outsideMusic !== 'Off' && me.outsideMusic !== 'StreamOnly' && !(me.abilities && me.abilities.addToLibrary === 'SaveOnly') && !!(data.trickle && data.trickle.perHour > 0);
    }

    function listSwitch(list, action, words, on) {
      var sw = switchControl(!!on, words + ', ' + list.name, async function () {
        sw.input.disabled = true;
        var r = await api('POST', '/me/imports/' + encodeURIComponent(list.id) + '/' + action, { on: sw.input.checked });
        sw.input.disabled = false;
        if (!r.ok) {
          sw.input.checked = !sw.input.checked;
          return F.toast((r.data && r.data.message) || F.errorOf(r), true);
        }
        if (r.data && r.data.message) F.toast(r.data.message);
        await reload();
      });
      return el('span', { class: 'fam-inline-switch' }, el('span', { class: 'fam-row-meta' }, words), sw.node);
    }

    function listSwitches(list) {
      if (!data.totals || list.gone || !list.matchedUtc) return null;
      var side = el('div', { class: 'fam-row-side imp-list-switches' });
      if (me.outsideMusic !== 'Off' && !cleanOnly(me)) side.appendChild(listSwitch(list, 'stream', IMPORT_WORDS.switches.stream, list.streamWithoutDownloading));
      if (mayKeep()) side.appendChild(listSwitch(list, 'get-missing', IMPORT_WORDS.switches.keep, list.getMissing));
      return side.childNodes.length ? side : null;
    }

    function drawLists(rows) {
      F.clear(lists);
      if (!rows.length) {
        lists.appendChild(el('li', { class: 'fam-quiet' }, 'No lists yet.'));
        return;
      }
      rows.forEach(function (list) {
        lists.appendChild(el('li', { class: 'fam-row stack' },
          el('span', { class: 'fam-row-ico', 'aria-hidden': 'true' }, F.icon('playlist')),
          el('div', { class: 'fam-row-main' },
            el('div', { class: 'fam-row-title' }, list.name),
            el('div', { class: 'fam-row-meta' }, countsLine(cleanOnly(me) ? Object.assign({}, list, { streamWithoutDownloading: false }) : list))),
          listSwitches(list)));
      });
    }

    async function keepAct(kind, button) {
      if (kind === 'pick') {
        var first = lists.querySelector('.imp-list-switches input[aria-label^="Keep copies"]');
        if (first) first.focus();
        else listsCard.scrollIntoView({ block: 'start' });
        return;
      }
      button.disabled = true;
      var r = kind === 'pause' || kind === 'resume'
        ? await api('POST', '/me/imports/pause', { paused: kind === 'pause' })
        : await api('POST', '/me/imports/get-missing', { on: kind === 'keep' });
      button.disabled = false;
      var words = (r.data && r.data.message) || (r.ok ? '' : F.errorOf(r));
      if (words) F.toast(words, !r.ok);
      await reload();
    }

    function drawKeep() {
      var state = keepState(data, me);
      F.clear(keepSlot);
      if (state) keepSlot.appendChild(keepCard(state, keepAct));
      var rows = data.lists || [];
      var waits = !!state && (state.kind === 'approval' || state.kind === 'asked') && rows.length > 0;
      var web = !cleanOnly(me) && me.outsideMusic !== 'Off' && rows.some(function (list) { return list.streamWithoutDownloading; });
      notice.hidden = !waits;
      notice.textContent = waits ? approvalLine(data.approval, web) : '';
    }

    drawKeep();
    drawLists(data.lists || []);

    F.clear(main);
    F.append(main, [
      pageHeader('playlist', 'Bring your music', 'Bring your playlists and liked songs from any music service.'),
      data.libraryProblem ? el('p', { class: 'notice notice-warn' }, data.libraryProblem) : null,
      notice,
      cleanOnly(me) && me.outsideMusic !== 'Off' ? el('p', { class: 'notice', role: 'status' }, IMPORT_WORDS.notes.kid) : null,
      keepSlot,
      card('Where is your music now?', 'Pick the service your playlists and liked songs are in. Octo shows the steps before anything opens.', null, grid),
      card('Upload the file', 'The CSV or TXT file TuneMyMusic made. On a phone it is in your Downloads.', null,
        el('div', { class: 'fam-form' }, el('label', { class: 'fam-label', for: 'fam-imp-file' }, 'File', file), upload)),
      card('Paste a list', 'One song a line, written Artist - Title.', null,
        el('div', { class: 'fam-form' },
          el('label', { class: 'fam-label', for: 'fam-imp-name' }, 'Name', name),
          el('label', { class: 'fam-label', for: 'fam-imp-text' }, 'Songs', text),
          paste)),
      listsCard
    ]);
  }

  function askSheet(song) {
    var max = (session.abilities && session.abilities.requestQuality) || 'Best';
    var rank = { Mp3: 0, Flac: 1, Best: 2 };
    var options = [['Best', 'Best there is'], ['Flac', 'FLAC'], ['Mp3', 'MP3']].filter(function (o) { return rank[o[0]] <= rank[max]; });
    var quality = options[0][0];
    var send = el('button', { class: 'btn btn-primary', type: 'button', onclick: async function () {
      var reply = await api('POST', '/me/requests', { id: song.id, quality: quality });
      if (!reply.ok) return F.toast(F.errorOf(reply), true);
      F.closeSheet();
      F.toast(reply.data.state === 'Done' ? 'It is in your library' : reply.data.state === 'Approved' ? 'Approved' : 'Asked. You will hear back.');
    } }, 'Ask for a copy');
    F.openSheet('Ask for a copy', el('div', { class: 'fam-form' },
      el('div', { class: 'fam-label' }, 'Quality', segmented(options, quality, function (v) { quality = v; }, 'Quality'))),
    { sub: song.title + (song.artist ? ' by ' + song.artist : ''), foot: [el('span'), send] });
  }

  function requestRow(request, options) {
    options = options || {};
    var isFix = request.kind === 'Fix';
    var fixLabel = isFix ? fixIssueLabel(request.fix) : '';
    var side = el('div', { class: 'fam-row-side' });
    var note = el('input', { class: 'set-input', placeholder: 'A note for them (optional)', 'aria-label': 'Note for ' + (request.displayName || request.username || 'them') });
    if (options.decide && request.state === 'Pending') {
      side.appendChild(el('button', { class: 'btn btn-sm btn-primary', type: 'button', onclick: function () { options.decide(request, true, note.value); } }, 'Approve'));
      side.appendChild(el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: function () { options.decide(request, false, note.value); } }, 'Decline'));
    }
    if (options.cancel && request.state === 'Pending') {
      side.appendChild(el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: function () { options.cancel(request); } }, 'Cancel'));
    }
    if (options.retry && !isFix && request.state === 'Failed' && request.quality === 'Flac') {
      side.appendChild(el('button', { class: 'btn btn-sm', type: 'button', onclick: function () { options.retry(request); } }, 'Try MP3'));
    }
    var meta = [request.artist, request.album].filter(Boolean).join(' · ');
    var who = options.decide ? request.displayName + ' asked ' + F.ago(request.created).toLowerCase() : 'Asked ' + F.ago(request.created).toLowerCase();
    var warning = !isFix && options.fullFor && options.fullFor(request) ? el('div', { class: 'fam-row-meta fam-warn-text' }, options.fullFor(request)) : null;
    var badges = isFix
      ? el('div', { class: 'fam-badges' }, stateBadge(request.state), badge('Song fix', 'accent'), fixLabel ? badge(fixLabel) : null)
      : el('div', { class: 'fam-badges' }, stateBadge(request.state), badge(qualityWord(request.quality)));
    return el('li', { class: 'fam-row stack' },
      cover(request.coverArt, request.title),
      el('div', { class: 'fam-row-main' },
        el('div', { class: 'fam-row-title' }, request.title || request.target),
        meta ? el('div', { class: 'fam-row-meta' }, meta) : null,
        el('div', { class: 'fam-row-meta' }, who),
        badges,
        request.note ? el('div', { class: 'fam-row-meta' }, '“' + request.note + '”') : null,
        request.failure ? el('div', { class: 'fam-row-meta fam-bad-text' }, request.failure) : null,
        warning,
        options.decide && request.state === 'Pending' ? el('div', { class: 'fam-note-field' }, note) : null),
      side);
  }

  async function viewRequests(main) {
    var reply = await api('GET', '/me/requests');
    if (!reply.ok) return failed(main, reply);
    var list = el('ul', { class: 'fam-list' });
    reply.data.forEach(function (request) {
      list.appendChild(requestRow(request, { cancel: async function (r) {
        if (!confirmIn('Cancel your request for ' + (r.title || 'this song') + '?')) return;
        var answer = await api('DELETE', '/me/requests/' + encodeURIComponent(r.id));
        if (!answer.ok) return F.toast(F.errorOf(answer), true);
        F.toast('Canceled');
        viewRequests(main);
      }, retry: async function (r) {
        var answer = await api('POST', '/me/requests', { id: r.target, quality: 'Mp3' });
        if (!answer.ok) return F.toast(F.errorOf(answer), true);
        F.toast(answer.data.state === 'Pending' ? 'Asked for an MP3. You will hear back.' : 'Asked for an MP3');
        viewRequests(main);
      } }));
    });
    F.clear(main);
    F.append(main, [
      pageHeader('tray', 'Requests', 'Copies you asked for, and what became of them. Cancel one that is still waiting.'),
      card(null, null, null, reply.data.length ? list
        : empty('tray', 'No requests yet. Ask for a copy of a saved song, here or in the Octo app.', el('a', { class: 'btn', href: '#/saved' }, 'Open saved songs')))
    ]);
  }

  // ── You: Ready to play ───────────────────────────────────────────────────────────────
  var KEEP_READY_KINDS = { import: 'Imported', mix: 'Mix', chart: 'Chart', family: 'Family playlist' };

  function keepReadyMeta(list) {
    var parts = [KEEP_READY_KINDS[list.kind] || 'Playlist'];
    if (!list.outside) {
      parts.push('every song is in your library');
    } else {
      parts.push(list.previewsReady + ' of ' + list.outside + ' ready');
      if (list.flacReady) parts.push(list.flacReady + ' as FLAC');
    }
    return parts.join(' · ');
  }

  async function viewReady(main) {
    var reply = await api('GET', '/me/keep-ready');
    if (!reply.ok) return failed(main, reply);
    var view = reply.data;
    var picked = function () {
      return view.lists.filter(function (list) { return list.picked; }).map(function (list) { return list.id; });
    };
    // Saves go one at a time, each from the choices as the clicks so far left them.
    var saving = Promise.resolve();
    var save = function () {
      saving = saving.then(async function () {
        var r = await api('PUT', '/me/keep-ready', { lists: picked(), mostPlayed: view.mostPlayed });
        if (!r.ok) F.toast(F.errorOf(r), true);
        else view = r.data;
        draw();
      });
    };
    var draw = function () {
      var most = switchControl(view.mostPlayed, 'Also the playlists I play most', function () {
        view.mostPlayed = most.input.checked;
        save();
      });
      var rows = view.lists.map(function (list) {
        return el('button', {
          type: 'button',
          class: 'kr-list',
          'aria-pressed': list.picked ? 'true' : 'false',
          'data-id': list.id,
          onclick: function () {
            list.picked = !list.picked;
            this.setAttribute('aria-pressed', list.picked ? 'true' : 'false');
            save();
          }
        },
        el('span', { class: 'kr-check', 'aria-hidden': 'true' }, F.icon('check')),
        el('span', { class: 'kr-text' },
          el('span', { class: 'kr-name' }, list.name),
          el('span', { class: 'kr-meta' }, keepReadyMeta(list))),
        list.byMostPlayed ? el('span', { class: 'kr-tag' }, 'Played most') : null);
      });
      var note = '';
      if (!view.enabled) note = 'Your family’s server keeps nothing ready right now. Ask the person who runs it to turn on Download songs ahead.';
      else if (!view.lists.length) note = 'None of your playlists can hold songs that aren’t in your library yet. Imported playlists streamed without downloading, mixes and charts show up here.';
      else if (view.mostPlayed && !view.listeningOn) note = 'Finding the playlists you play most needs Listening on.';
      // The row that had the focus keeps it through the redraw.
      var focused = document.activeElement && document.activeElement.closest && document.activeElement.closest('.kr-list');
      var focusedId = focused ? focused.getAttribute('data-id') : null;
      F.clear(main);
      F.append(main, [
        pageHeader('stack', 'Ready to play', 'Playlists you pick start right away in any app, even songs that aren’t in your library yet.'),
        rowsCard([
          setRow('Also the playlists I play most', 'Keeps the three playlists you play from most ready too, from what you play in any app.', most.node),
          rows.length ? el('div', { class: 'kr-lists', role: 'group', 'aria-label': 'Playlists to keep ready' }, rows) : null,
          note ? el('div', { class: 'set-row kr-note-row' }, el('span', { class: 'set-info-d kr-note', role: 'status' }, note)) : null
        ])
      ]);
      if (focusedId) {
        var again = main.querySelector('.kr-list[data-id="' + CSS.escape(focusedId) + '"]');
        if (again) again.focus();
      }
    };
    draw();
  }

  // ── You: Audio quality and Account ───────────────────────────────────────────────────
  async function viewQuality(main) {
    var reply = await api('GET', '/me');
    if (!reply.ok) return failed(main, reply);
    var q = reply.data.quality;
    var help = el('p', { class: 'fam-help' });
    var save = async function (place, value) {
      var body = {};
      body[place] = value;
      var r = await api('PUT', '/me/quality', body);
      if (!r.ok) return F.toast(F.errorOf(r), true);
      q = r.data;
      F.toast(place === 'home' ? 'At home: ' + value : 'Away: ' + value);
      describe();
    };
    var describe = function () {
      var lines = ['At home: ' + QUALITY_HELP[q.home] + ' Away: ' + QUALITY_HELP[q.away]];
      if (q.familyLimitKbps > 0) lines.push('Your family plan limits listening to ' + q.familyLimitKbps + ' kbps.');
      if (q.familyAwayLimitKbps > 0) lines.push('Your family plan limits away listening to ' + q.familyAwayLimitKbps + ' kbps.');
      help.textContent = lines.join(' ');
    };
    describe();
    F.clear(main);
    F.append(main, [
      pageHeader('sliders', 'Audio quality', 'What Octo sends your devices, at home and away. Each device can follow this or let its app decide, under Devices.'),
      rowsCard([
        setRow('At home', 'On your home network.', segmented(QUALITIES, q.home, function (v) { save('home', v); }, 'Quality at home')),
        setRow('Away from home', 'Everywhere else, often on mobile data.', segmented(QUALITIES, q.away, function (v) { save('away', v); }, 'Quality away from home')),
        el('div', { class: 'set-row' }, help)
      ]),
      el('p', { class: 'fam-help fam-gap' }, 'Songs from outside the library already stream at about 128 to 160 kbps, so these choices leave them as they are.')
    ]);
  }

  async function viewAccount(main) {
    var replies = await Promise.all([api('GET', '/me'), api('GET', '/me/login')]);
    if (!replies[0].ok) return failed(main, replies[0]);
    var password = passwordCard();
    var getOcto = getOctoCard();
    F.clear(main);
    F.append(main, [
      pageHeader('key', 'Account', 'Your login for every app, your password, your Last.fm and ListenBrainz scrobbles, and where your notifications go.'),
      replies[1].ok ? loginCard(replies[1].data, function () { focusPassword(password); }) : null,
      password,
      handOverCard(),
      getOcto,
      lastFmCard(),
      listenBrainzCard(),
      ntfyCard(replies[0].data),
      replies[0].data.mayLeave === true ? leaveCard(replies[0].data) : null
    ]);
    if (/[?&]password/.test(location.hash)) focusPassword(password);
    if (/[?&]get(?:&|$)/.test(location.hash)) getOcto.scrollIntoView({ block: 'start' });
  }

  function focusPassword(card) {
    var calm = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
    card.scrollIntoView({ behavior: calm ? 'auto' : 'smooth', block: 'start' });
    var input = card.querySelector('input');
    if (input) input.focus({ preventScroll: true });
  }

  // "Your login": what to type in any app. `onChange` runs from its Change password button.
  function loginCard(login, onChange) {
    return card('Your login', 'One login for every app: Octo, Symfonium, Feishin and any Subsonic app.', null,
      F.loginCard(login, { changePassword: onChange || function () { location.hash = '#/account?password'; } }));
  }

  // Signing in on a new device by QR code starts from an app that is already signed in.
  function handOverCard() {
    return card('Sign in on another device', null, null,
      el('p', { class: 'fam-where-uses' }, F.icon('qr'),
        el('span', null, 'Open the Octo app on a device that is already signed in and choose ', el('strong', null, 'Sign in on another device'), '. It shows a QR code: scan it on the new device and allow it, and the new device is signed in without typing.')),
      el('p', { class: 'fam-help' }, 'This page cannot show that code: it never holds your password.'));
  }

  function getOctoCard() {
    return card('Get the Octo app', 'Sign in with your username and password.', null,
      window.OctoApps ? el('div', { class: 'fam-gap' }, F.getOcto()) : null);
  }

  function leaveCard(me) {
    return card('Leave the family', 'Your login stops working on every app and device.', null,
      el('div', { class: 'fam-actions' },
        el('button', { class: 'btn btn-ghost btn-danger', type: 'button', onclick: function () { leaveSheet(me); } }, 'Leave the family')));
  }

  function leaveSheet(me) {
    var owner = String(me.ownerName || '').trim() || 'the owner';
    var confirmInput = el('input', { class: 'set-input', id: 'confirm-leave', autocapitalize: 'none', spellcheck: 'false', autocomplete: 'off' });
    var error = el('p', { class: 'field-error', role: 'alert' });
    var cancel = el('button', { class: 'btn btn-ghost', type: 'button', onclick: F.closeSheet }, 'Cancel');
    var button = el('button', { class: 'btn btn-primary btn-destructive', type: 'submit', form: 'leave-family', disabled: true }, 'Leave the family');
    var matches = function () { return confirmInput.value.trim().toLowerCase() === String(me.username).toLowerCase(); };
    confirmInput.addEventListener('input', function () { button.disabled = !matches(); });
    var form = el('form', { class: 'fam-form', id: 'leave-family', onsubmit: async function (e) {
      e.preventDefault();
      if (!matches()) return;
      error.textContent = '';
      button.disabled = true;
      cancel.disabled = true;
      var r = await api('POST', '/me/leave', { confirm: confirmInput.value.trim() });
      cancel.disabled = false;
      if (r.status === 204 || r.status === 202 || r.status === 401 || (r.data && r.data.code === 'not_member')) {
        F.closeSheet();
        session = null;
        location.hash = '';
        renderSignIn('You left the family on ' + location.host + '.');
        return;
      }
      button.disabled = false;
      var refused = r.status === 503 ? 'Octo couldn’t finish that. Nothing is lost; try again.' : F.errorOf(r);
      if (!stillOpen(sheet, form)) return F.toast(refused, true);
      error.textContent = refused;
      if (r.status === 503) button.textContent = 'Try again';
    } },
    el('ul', { class: 'fam-lines' },
      el('li', null, 'Your login stops working on every app and device.'),
      el('li', null, 'Your playlists, likes and imported lists are deleted. Requests still waiting are canceled.'),
      el('li', null, 'Octo stops keeping copies for you.'),
      el('li', null, 'Songs only you added stay with ' + owner + '.'),
      el('li', null, 'The owner can invite you again, but what is deleted does not come back.')),
    el('label', { class: 'fam-label', for: 'confirm-leave' }, 'Type ' + me.username + ' to confirm', confirmInput),
    error);
    var sheet = F.openSheet('Leave the family?', form, { foot: [cancel, button] });
    confirmInput.focus();
  }

  function randomTopic() {
    var letters = 'abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789';
    var bytes = new Uint8Array(24);
    crypto.getRandomValues(bytes);
    return Array.prototype.map.call(bytes, function (b) { return letters.charAt(b % letters.length); }).join('');
  }

  function ntfyCard(me) {
    var input = el('input', { class: 'set-input fam-mono', value: me.ntfyTopic || '', placeholder: 'A private topic name', autocomplete: 'off', spellcheck: 'false', 'aria-label': 'ntfy topic' });
    var save = async function () {
      var reply = await api('PUT', '/me/ntfy', { topic: input.value.trim() });
      if (!reply.ok) return F.toast(F.errorOf(reply), true);
      F.toast(input.value.trim() ? 'Pushes go to this topic now' : 'Pushes are off');
    };
    return card('Notifications', 'A push when a request is approved, declined, added or fails. Install the ntfy app and subscribe to your topic.', null,
      el('div', { class: 'fam-form' },
        el('div', { class: 'set-inline' }, input),
        el('div', { class: 'fam-actions' },
          el('button', { class: 'btn btn-ghost', type: 'button', onclick: function () { input.value = randomTopic(); } }, 'Suggest a private topic'),
          el('button', { class: 'btn btn-primary', type: 'button', onclick: save }, 'Save')),
        el('p', { class: 'fam-help' }, 'Anyone who knows a topic name can read it, so use a long random one. Leave it empty for no pushes.')));
  }

  function lastFmCard() {
    var body = el('div', { class: 'fam-form' }, el('p', { class: 'fam-quiet' }, 'Loading'));
    var node = card('Last.fm', 'Send what you play to your own Last.fm account.', null, body);
    var load = async function () {
      var reply = await api('GET', '/me/lastfm');
      F.clear(body);
      if (!reply.ok) return body.appendChild(el('p', { class: 'field-error' }, F.errorOf(reply)));
      var info = reply.data;
      if (!info.available) {
        return body.appendChild(el('p', { class: 'fam-quiet' }, 'Last.fm is not set up on this server yet. Ask whoever runs it to add a Last.fm API key.'));
      }
      var user = info.user;
      if (user && user.connected) {
        body.appendChild(el('p', null, 'Connected as ', el('strong', null, user.lastFmUser || 'your account'), '.'));
        body.appendChild(el('div', null, el('button', { class: 'btn btn-ghost', type: 'button', onclick: async function () {
          if (!confirmIn('Disconnect Last.fm? What you play stops being sent.')) return;
          var r = await api('POST', '/me/lastfm/disconnect', {});
          if (!r.ok) return F.toast(F.errorOf(r), true);
          F.toast('Disconnected');
          load();
        } }, 'Disconnect')));
        return;
      }
      body.appendChild(el('ol', { class: 'fam-steps' },
        el('li', null, 'Press Connect and approve Octo on last.fm, signed in as you.'),
        el('li', null, 'Come back and press Finish.')));
      body.appendChild(el('div', { class: 'fam-actions' },
        el('button', { class: 'btn btn-primary', type: 'button', onclick: async function () {
          var r = await api('POST', '/me/lastfm/connect', {});
          if (!r.ok) return F.toast(F.errorOf(r), true);
          window.open(r.data.url, '_blank', 'noopener');
        } }, 'Connect'),
        el('button', { class: 'btn btn-ghost', type: 'button', onclick: async function () {
          var r = await api('POST', '/me/lastfm/finish', {});
          if (!r.ok) return F.toast(r.status === 409 ? 'Last.fm has not seen your approval yet.' : F.errorOf(r), true);
          F.toast('Connected');
          load();
        } }, 'Finish')));
    };
    load();
    return node;
  }

  function listenBrainzCard() {
    var body = el('div', { class: 'fam-form' }, el('p', { class: 'fam-quiet' }, 'Loading'));
    var node = card('ListenBrainz', 'Send what you play to an account of your own.', null, body);
    var load = async function () {
      var reply = await api('GET', '/me/listenbrainz');
      F.clear(body);
      if (!reply.ok) return body.appendChild(el('p', { class: 'field-error' }, F.errorOf(reply)));
      var info = reply.data;
      if (info.trouble && info.trouble.message) {
        body.appendChild(el('p', { class: 'field-error', role: 'alert' }, info.trouble.message));
      }
      var servers = info.servers && info.servers.length > 1 ? info.servers : [];
      var linkedTo = info.server || 'ListenBrainz';
      if (info.configured) {
        body.appendChild(el('p', null, 'Your ' + linkedTo + ' token is saved.'));
      }
      if (!info.enabled) {
        body.appendChild(el('p', { class: 'fam-quiet' }, 'ListenBrainz sending is off on this server right now, so plays are not being sent. Ask whoever runs it to turn it back on.'));
      } else if (info.libraryPlays === false) {
        body.appendChild(el('p', { class: 'fam-quiet' }, 'Only songs outside your library and internet radio are sent by Octo right now. Library songs are left to Navidrome.'));
      }
      var input = el('input', {
        class: 'set-input fam-mono',
        type: 'password',
        autocomplete: 'new-password',
        spellcheck: 'false',
        'aria-label': 'ListenBrainz user token'
      });
      var help = el('p', { class: 'fam-help' });
      var pick = el('select', { class: 'set-input', 'aria-label': 'Where your token is from', onchange: describe },
        servers.map(function (name) { return el('option', { value: name }, name); }));
      if (servers.length) pick.value = linkedTo;
      var picked = function () { return servers.length ? pick.value : 'ListenBrainz'; };
      function describe() {
        var own = picked() !== 'ListenBrainz';
        input.setAttribute('aria-label', own ? 'API key from ' + picked() : 'ListenBrainz user token');
        input.placeholder = info.configured && picked() === linkedTo ? 'Paste a new token to replace it' : (own ? 'Your API key' : 'Your ListenBrainz user token');
        help.textContent = (own ? 'Make an API key in ' + picked() + "'s own settings." : 'Find your user token under Settings on listenbrainz.org.')
          + ' Octo checks it before saving and never shares it with other members.';
      }
      describe();
      var status = el('p', { class: 'inline-note', role: 'status', hidden: true });
      var saveBtn = el('button', { class: 'btn btn-primary', type: 'button', onclick: async function () {
        var token = input.value.trim();
        if (!token) {
          status.hidden = false;
          status.className = 'inline-note error';
          status.textContent = picked() === 'ListenBrainz' ? 'Paste your ListenBrainz user token first.' : 'Paste your API key from ' + picked() + ' first.';
          input.focus();
          return;
        }
        saveBtn.disabled = true;
        status.hidden = false;
        status.className = 'inline-note busy';
        status.textContent = 'Checking and saving';
        var r = await api('PUT', '/me/listenbrainz', servers.length ? { token: token, server: picked() } : { token: token });
        saveBtn.disabled = false;
        if (!r.ok) {
          status.className = 'inline-note error';
          status.textContent = F.errorOf(r);
          return;
        }
        F.toast(r.data.detail || 'ListenBrainz token saved');
        load();
      } }, info.configured ? 'Replace token' : 'Save token');
      var actions = el('div', { class: 'fam-actions' }, saveBtn);
      if (info.configured) {
        var checkBtn = el('button', { class: 'btn btn-ghost', type: 'button', onclick: async function () {
          checkBtn.disabled = true;
          status.hidden = false;
          status.className = 'inline-note busy';
          status.textContent = 'Checking';
          var r = await api('POST', '/me/listenbrainz/validate', {});
          checkBtn.disabled = false;
          if (!r.ok) {
            status.className = 'inline-note error';
            status.textContent = F.errorOf(r);
            return;
          }
          status.className = 'inline-note ' + (r.data.valid ? 'ok' : 'error');
          status.textContent = r.data.detail || (r.data.valid ? 'Valid token.' : linkedTo + ' did not accept this token.');
          if (r.data.valid && info.trouble) load();
        } }, 'Check');
        var disconnectBtn = el('button', { class: 'btn btn-ghost', type: 'button', onclick: async function () {
          if (!confirmIn('Disconnect ' + linkedTo + '? What you play stops being sent.')) return;
          var r = await api('DELETE', '/me/listenbrainz', {});
          if (!r.ok) return F.toast(F.errorOf(r), true);
          F.toast('Disconnected');
          load();
        } }, 'Disconnect');
        actions.appendChild(checkBtn);
        actions.appendChild(disconnectBtn);
      }
      if (servers.length) body.appendChild(el('label', { class: 'fam-label' }, 'Your listens go to', pick));
      body.appendChild(el('div', { class: 'set-inline' }, input));
      body.appendChild(actions);
      body.appendChild(status);
      body.appendChild(help);
    };
    load();
    return node;
  }

  function passwordCard() {
    var current = el('input', { class: 'set-input', type: 'password', autocomplete: 'current-password', id: 'pw-current' });
    var next = el('input', { class: 'set-input', type: 'password', autocomplete: 'new-password', id: 'pw-next', minlength: 8 });
    var error = el('p', { class: 'field-error', role: 'alert' });
    var form = el('form', { class: 'fam-form', onsubmit: async function (e) {
      e.preventDefault();
      error.textContent = '';
      if (!confirmIn('Change your password? Every app and browser signed in with the old one is signed out, and needs the new one.')) return;
      var reply = await api('PUT', '/me/password', { current: current.value, next: next.value });
      if (!reply.ok) { error.textContent = F.errorOf(reply); return; }
      current.value = '';
      next.value = '';
      F.toast('Password changed. Sign in again on your apps with the new one.');
    } },
    el('div', { class: 'set-grid2' },
      el('label', { class: 'fam-label', for: 'pw-current' }, 'Current password', current),
      el('label', { class: 'fam-label', for: 'pw-next' }, 'New password', next, F.strengthHint(next))),
    error,
    el('div', null, el('button', { class: 'btn btn-primary', type: 'submit' }, 'Change password')));
    return card('Password', 'Changing it signs you out everywhere: every app and browser needs the new one.', null, form);
  }

  // ── The outside address ──────────────────────────────────────────────────────────────
  // Where the dashboard keeps it: its Music server page, at the outside address field.
  var OUTSIDE_ADDRESS = '/admin/#subsonic/public-address';

  /** A link to the dashboard's `path`, on the dashboard's own port when the session names one. */
  function dashboardLink(path) {
    return F.dashboardHref(session && session.dashboardPort, location.hostname, path);
  }

  // The owner's inline field for the outside address, with Save and the reachability check
  // in plain words. `onSaved(publicUrl, words)` runs after a save.
  function addressField(onSaved) {
    var input = el('input', { class: 'set-input fam-mono', type: 'text', inputmode: 'url', autocomplete: 'off', spellcheck: 'false', autocapitalize: 'none',
      placeholder: 'https://music.example.com', 'aria-label': 'Outside address', value: session.publicUrl || session.suggestedPublicUrl || '' });
    var result = el('p', { class: 'inline-note', role: 'status', hidden: true });
    var save = el('button', { class: 'btn btn-primary', type: 'submit' }, 'Save');
    var form = el('form', { class: 'fam-address', onsubmit: async function (e) {
      e.preventDefault();
      save.disabled = true;
      result.hidden = false;
      result.className = 'inline-note busy';
      result.textContent = 'Saving';
      var r = await api('PUT', '/public-address', { url: input.value.trim() });
      if (!r.ok) {
        save.disabled = false;
        result.className = 'inline-note error';
        result.textContent = F.errorOf(r);
        return;
      }
      session.publicUrl = r.data.publicUrl;
      var words = 'Saved.';
      if (r.data.publicUrl) {
        result.textContent = 'Saved. Checking it from here';
        var check = await api('POST', '/public-address/check', {});
        words = check.ok ? 'Saved. ' + check.data.message : 'Saved.';
        result.className = 'inline-note ' + (check.ok && check.data.reachable ? 'ok' : 'info');
      } else {
        result.className = 'inline-note ok';
      }
      result.textContent = words;
      save.disabled = false;
      if (onSaved) onSaved(r.data.publicUrl, words);
    } },
    el('div', { class: 'set-inline' }, input, save),
    session.suggestedPublicUrl && !session.publicUrl ? el('p', { class: 'fam-help' }, 'Octo saw your reverse proxy use ', el('code', null, session.suggestedPublicUrl), '. Check it is right, then save.') : null,
    result);
    return form;
  }

  // The notice when links only work at home: what it means, the dashboard's control, and the
  // inline field for the owner.
  function addressNotice(onSaved) {
    return el('section', { class: 'notice notice-warn fam-address-notice' },
      el('p', null, el('strong', null, 'Set your outside address.'), ' Without it, invite links and everyone’s apps only work on your home network.'),
      session.owner
        ? el('div', { class: 'fam-stack' },
          el('div', null, el('a', { class: 'btn btn-sm', href: dashboardLink(OUTSIDE_ADDRESS) }, F.icon('out'), 'Set it on Music server')),
          el('p', { class: 'fam-help' }, 'Or type it here:'),
          addressField(onSaved))
        : el('p', { class: 'fam-help' }, 'Ask whoever runs this server to set its outside address.'));
  }

  // ── Family: Members ──────────────────────────────────────────────────────────────────
  async function viewMembers(main) {
    if (!session.familyEnabled) return viewFamilyOff(main);
    var replies = await Promise.all([api('GET', '/members'), api('GET', '/unrated'), api('GET', '/devices')]);
    if (!replies[0].ok) return failed(main, replies[0]);
    var members = replies[0].data;
    var devices = replies[2].ok ? replies[2].data : [];
    var addButton = function (words) {
      return el('button', { class: 'btn btn-primary', type: 'button', onclick: addMemberSheet }, F.icon('plus'), words);
    };
    var parts = [pageHeader('users', 'Members', 'Everyone you share your music with. Add someone, send them their link, and choose what they can do.', addButton('Add someone'))];
    if (!session.publicUrl) parts.push(addressNotice(function () { route(); }));
    if (session.links === 'Copy' && session.linksMessage) {
      parts.push(el('div', { class: 'notice notice-warn', role: 'status' }, session.linksMessage));
    }
    if (session.proxyWarning) {
      parts.push(el('div', { class: 'notice notice-warn', role: 'alert' }, session.proxyWarning));
    }
    var unrated = replies[1].ok ? replies[1].data : null;
    if (unrated && unrated.count > 0) {
      var mark = el('button', { class: 'btn btn-sm', type: 'button', onclick: async function () {
        mark.disabled = true;
        var r = await api('POST', '/unrated/mark', {});
        mark.disabled = false;
        F.toast(r.ok ? r.data.message : F.errorOf(r), !r.ok);
      } }, 'Mark them now');
      parts.push(el('div', { class: 'notice fam-notice-row' },
        el('div', null,
          el('strong', null, unrated.count + (unrated.count === 1 ? ' song has' : ' songs have') + ' no explicit mark. '),
          'Kid profiles cannot tell whether those are clean. Octo can look them up and mark them.'),
        mark));
    }
    var grid = null;
    if (!members.length) {
      parts.push(card(null, null, null, empty('users', 'No one yet. Add the first member of your family: they get a link to choose a password, then sign in on any app.',
        addButton('Add someone'))));
    } else {
      grid = el('div', { class: 'fam-grid two' }, memberCards(members, devices));
      parts.push(grid);
    }
    F.clear(main);
    F.append(main, parts);
    watchRemovals(main, grid, !!grid && anyRemoving(members));
  }

  var membersPoll = null;

  function anyRemoving(members) {
    return members.some(function (m) { return m.removing; });
  }

  function memberCards(members, devices) {
    return members.map(function (m) {
      var node = memberCard(m, devices.filter(function (d) { return d.username.toLowerCase() === m.username.toLowerCase(); }));
      node.setAttribute('data-member', m.username.toLowerCase());
      return node;
    });
  }

  function watchRemovals(main, grid, again) {
    clearTimeout(membersPoll);
    membersPoll = again ? setTimeout(function () { refreshMembers(main, grid); }, 5000) : null;
  }

  async function refreshMembers(main, grid) {
    membersPoll = null;
    var shown = function () { return currentView() === 'members' && main.isConnected && main.contains(grid); };
    if (!shown()) return;
    var replies = await Promise.all([api('GET', '/members'), api('GET', '/devices')]);
    if (!shown()) return;
    if (!replies[0].ok) return watchRemovals(main, grid, true);
    var members = replies[0].data;
    if (!members.length) return viewMembers(main);
    var devices = replies[1].ok ? replies[1].data : [];
    var old = {};
    Array.prototype.slice.call(grid.children).forEach(function (node) { old[node.getAttribute('data-member')] = node; });
    memberCards(members, devices).forEach(function (fresh) {
      var key = fresh.getAttribute('data-member');
      var was = old[key];
      delete old[key];
      if (!was) grid.appendChild(fresh);
      else if (!was.querySelector('details[open]') && !was.contains(document.activeElement)) {
        grid.insertBefore(fresh, was);
        was.remove();
      }
    });
    Object.keys(old).forEach(function (key) { old[key].remove(); });
    watchRemovals(main, grid, anyRemoving(members));
  }

  async function viewFamilyOff(main) {
    var parts = [pageHeader('users', 'Family is off', 'Family gives the people you share your music with their own sign-in, library and devices.')];
    if (session.role === 'Owner') {
      var report = el('div');
      var button = el('button', { class: 'btn btn-primary', type: 'button', onclick: async function () {
        button.disabled = true;
        var r = await api('POST', '/enable', { enabled: true });
        button.disabled = false;
        if (!r.ok) { F.clear(report).appendChild(el('p', { class: 'notice notice-error' }, F.errorOf(r))); return; }
        F.toast('Family is on');
        start();
      } }, 'Turn on Family');
      parts.push(card('Turn it on', null, null,
        el('p', null, 'Octo makes a folder for each member at ', el('code', null, session.membersPath), session.serverMode === 'octo'
          ? ' and indexes it directly in Octo\'s library.'
          : '. Navidrome needs to see that folder at the same path.'),
        el('div', { class: 'fam-actions' }, button),
        report));
    } else {
      parts.push(card(null, null, null, el('p', null, 'Ask whoever runs this server to turn Family on.')));
    }
    F.clear(main);
    F.append(main, parts);
  }

  function mayRemove(m) {
    return String(m.username).toLowerCase() !== String(session.username).toLowerCase() && (session.role === 'Owner' || m.role !== 'CoAdmin');
  }

  function memberCard(m, devices) {
    var limit = m.storageLimitGb > 0 ? m.storageLimitGb * 1e9 : 0;
    var badges = [badge(ROLE_WORDS[m.role] || m.role, 'accent')];
    if (m.musicGoesTo === 'Shared') badges.push(badge('Music goes to shared', ''));
    if (m.suspended) badges.push(badge('Paused', 'bad'));
    if (!m.joined) badges.push(badge('Has not joined yet', 'warn'));
    if (m.needsPassword) badges.push(badge('Needs a new password', 'warn'));
    if (m.playingNow) badges.push(badge('Playing now', 'good'));
    if (m.pendingRequests) badges.push(badge(m.pendingRequests + (m.pendingRequests === 1 ? ' request waiting' : ' requests waiting'), 'warn'));
    if (m.removing) badges.push(badge('Being removed', 'warn'));
    var more = el('details', { class: 'fam-more' },
      el('summary', { class: 'btn btn-sm btn-ghost', 'aria-label': 'More for ' + m.displayName }, 'More', F.icon('caretDown')),
      el('div', { class: 'fam-more-menu' },
        el('button', { type: 'button', onclick: function () { suspend(m); } }, m.suspended ? 'Resume listening' : 'Pause listening'),
        el('button', { type: 'button', onclick: function () { repair(m); } }, 'Repair their account'),
        mayRemove(m) ? el('button', { type: 'button', class: 'fam-danger', onclick: function () { removeSheet(m); } }, 'Remove from the family') : null));
    return el('section', { class: 'info-card fam-card fam-member' },
      el('div', { class: 'fam-member-head' },
        F.avatar(m.displayName, 'fam-avatar-lg'),
        el('div', { class: 'fam-row-main' },
          el('h2', { class: 'fam-member-name' }, m.displayName),
          el('div', { class: 'fam-row-meta' }, m.username + ' · ' + m.devices + (m.devices === 1 ? ' device' : ' devices')),
          el('div', { class: 'fam-badges' }, badges))),
      meter(m.storageUsedBytes, limit, 'Their library'),
      m.removeProblem && !m.removing ? el('div', { class: 'fam-actions' },
        el('span', { class: 'fam-row-meta fam-bad-text' }, 'Removing stopped: ' + m.removeProblem),
        el('button', { class: 'btn btn-sm', type: 'button', onclick: function () { removeSheet(m); } }, 'Try again')) : null,
      m.removing ? null : el('div', { class: 'fam-actions' },
        el('button', { class: 'btn btn-sm btn-primary', type: 'button', onclick: function () { editMemberSheet(m); } }, 'Edit'),
        el('button', { class: 'btn btn-sm', type: 'button', onclick: function () { memberDevicesSheet(m, devices); } }, 'Devices'),
        m.joined
          ? el('button', { class: 'btn btn-sm', type: 'button', onclick: function () { resetPassword(m); } }, 'Reset password')
          : el('button', { class: 'btn btn-sm', type: 'button', onclick: function () { inviteDialog(m, null); } }, 'Send their link'),
        more));
  }

  function refreshFamily() {
    if (currentView() === 'members') route();
  }

  async function suspend(m) {
    if (!m.suspended && !confirmIn('Pause ' + m.displayName + '? Their devices stop playing until you resume them.')) return;
    var r = await api('PUT', '/members/' + encodeURIComponent(m.username), { suspended: !m.suspended });
    if (!r.ok) return F.toast(F.errorOf(r), true);
    F.toast(r.data.suspended ? m.displayName + ' is paused' : m.displayName + ' can listen again');
    refreshFamily();
  }

  async function repair(m) {
    var r = await api('POST', '/members/' + encodeURIComponent(m.username) + '/repair', {});
    F.toast(r.ok ? 'Repaired ' + m.displayName + '’s account' : F.errorOf(r), !r.ok);
  }

  function memberDevicesSheet(m, devices) {
    var list = el('ul', { class: 'fam-list' });
    devices.forEach(function (d) {
      list.appendChild(deviceRow(d, { forget: '/devices/', after: function () { F.closeSheet(); refreshFamily(); } }));
    });
    var reset = m.joined ? el('button', { class: 'btn', type: 'button', onclick: function () { resetPassword(m); } }, F.icon('key'), 'Reset password') : null;
    F.openSheet(m.displayName + '’s devices', devices.length ? list : empty('phone', m.joined ? 'No devices yet. They show up as ' + m.displayName + ' signs in on apps.' : m.displayName + ' has not joined yet. Their devices show up once they sign in.'),
      { sub: 'Octo adds devices as they sign in. To sign ' + m.displayName + ' out everywhere, reset their password.', foot: [el('span'), reset] });
  }

  // The shared libraries a member sees; `onChange` hears every change.
  async function librariesPicker(current, onChange) {
    var reply = await api('GET', '/libraries');
    var shared = reply.ok ? reply.data.filter(function (l) { return !l.personal; }) : [];
    var picked = pickedLibraries(shared, current);
    var box = el('div', { class: 'set-card fam-rows' });
    var allSwitch = switchControl(picked.every, 'Every shared library');
    var ids = el('div', { hidden: picked.every });
    var apart = el('div');
    var changed = function () { if (onChange) onChange(); };
    shared.forEach(function (l) {
      var check = switchControl(picked.ids.indexOf(l.id) >= 0, l.name);
      check.input.setAttribute('data-id', l.id);
      check.input.addEventListener('change', changed);
      (l.adminsOnly ? apart : ids).appendChild(setRow(l.name, l.adminsOnly ? 'Only for the people you turn it on for. ' + l.path : l.path, check.node));
    });
    var inputs = function (part) { return Array.prototype.slice.call(part.querySelectorAll('input')); };
    var isOn = function (input) { return input.checked; };
    var idOf = function (input) { return Number(input.getAttribute('data-id')); };
    allSwitch.input.addEventListener('change', function () { ids.hidden = allSwitch.input.checked; changed(); });
    box.appendChild(setRow('Every shared library', 'Libraries you add for everyone later are shared too.', allSwitch.node));
    box.appendChild(ids);
    if (apart.childNodes.length) box.appendChild(apart);
    // Whether every library shared with everyone now is on, however it was chosen.
    box.seesEvery = function () {
      return allSwitch.input.checked || inputs(ids).every(isOn);
    };
    box.value = function () {
      var extra = inputs(apart).filter(isOn).map(idOf);
      if (allSwitch.input.checked && !extra.length) return 'All';
      return inputs(ids).filter(function (i) { return allSwitch.input.checked || i.checked; }).map(idOf).concat(extra);
    };
    return box;
  }

  // ── Picked libraries
  // What the picker shows for a member's stored choice. "All" leaves out libraries kept for admins,
  // so giving one of those to a member stores ids; with every other library among them, the
  // member still reads as seeing every shared library.
  function pickedLibraries(shared, current) {
    var open = shared.filter(function (l) { return !l.adminsOnly; }).map(function (l) { return l.id; });
    if (!Array.isArray(current)) return { every: true, ids: open };
    var has = function (id) { return current.indexOf(id) >= 0; };
    var extra = shared.some(function (l) { return l.adminsOnly && has(l.id); });
    var every = extra && open.every(has);
    return { every: every, ids: every ? open.concat(current) : current.slice() };
  }
  // ── end Picked libraries

  // ── Account picker
  // Who joins: someone new, or someone the server already has an account for, whose favorites stay
  // theirs. Nothing when every account is in the family.
  function accountPicker(accounts, onPick) {
    if (!accounts.length) return null;
    var asNew = 'Someone new starts with no favorites of their own.';
    var asTheyAre = 'Their favorites, ratings and playlists stay with them. Apps already signed in to this account will have to sign in again.';
    var help = el('span', { class: 'fam-help', 'aria-live': 'polite' }, asNew);
    var options = [el('option', { value: '' }, 'Someone new')].concat(accounts.map(function (account) {
      var name = account.name && account.name.toLowerCase() !== account.username ? account.name + ' (' + account.username + ')' : account.username;
      return el('option', { value: account.username }, name);
    }));
    var select = el('select', { class: 'set-input', id: 'new-account', onchange: function () {
      var picked = accounts.filter(function (account) { return account.username === select.value; })[0] || null;
      help.textContent = picked ? asTheyAre : asNew;
      onPick(picked);
    } }, options);
    return el('label', { class: 'fam-label', for: 'new-account' }, 'Account on this server', select, help);
  }
  // ── end Account picker

  async function addMemberSheet() {
    var preset = 'Listener';
    var username = el('input', { class: 'set-input', id: 'new-username', autocapitalize: 'none', spellcheck: 'false', autocomplete: 'off', placeholder: 'alex', required: true });
    var displayName = el('input', { class: 'set-input', id: 'new-name', autocomplete: 'off', placeholder: 'Alex' });
    var presetHelp = el('p', { class: 'fam-help' }, presetWords(preset));
    var presets = [['Listener', 'Listener'], ['Member', 'Member'], ['Kid', 'Kid']];
    if (session.role === 'Owner') presets.push(['CoAdmin', 'Co-admin']);
    var away = switchControl(true, 'Allow listening away from home');
    var error = el('p', { class: 'field-error', role: 'alert' });
    var loaded = await Promise.all([librariesPicker('All'), api('GET', '/accounts')]);
    var libraries = loaded[0];
    var accounts = loaded[1].ok && Array.isArray(loaded[1].data) ? loaded[1].data : [];
    var adopt = false;
    var submit = el('button', { class: 'btn btn-primary', type: 'submit', form: 'add-member' }, 'Add');
    var bringIn = function (on) {
      adopt = on;
      submit.textContent = on ? 'Bring them into the family' : 'Add';
    };
    username.addEventListener('input', function () { bringIn(false); });
    var usernameRules = 'Lowercase letters, numbers, dots, dashes or underscores.';
    var usernameHelp = el('span', { class: 'fam-help' }, usernameRules);
    var who = accountPicker(accounts, function (account) {
      error.textContent = '';
      username.value = account ? account.username : '';
      username.readOnly = !!account;
      usernameHelp.textContent = account ? 'Stays as it is.' : usernameRules;
      displayName.value = account && account.name !== account.username ? account.name : '';
      bringIn(!!account);
    });
    var form = el('form', { class: 'fam-form', id: 'add-member', onsubmit: async function (e) {
      e.preventDefault();
      error.textContent = '';
      submit.disabled = true;
      var r = await api('POST', '/members', {
        username: username.value.trim().toLowerCase(),
        displayName: displayName.value.trim(),
        preset: preset,
        sharedLibraries: libraries.value(),
        adopt: adopt,
        away: away.input.checked
      });
      submit.disabled = false;
      if (!r.ok) {
        error.textContent = F.errorOf(r);
        if (r.status === 409 && /already has a Navidrome account/.test(F.errorOf(r))) bringIn(true);
        return;
      }
      inviteDialog(r.data.member, r.data);
      refreshFamily();
    } },
    who,
    el('div', { class: 'set-grid2' },
      el('label', { class: 'fam-label', for: 'new-name' }, 'Name', displayName, el('span', { class: 'fam-help' }, 'How the family sees them.')),
      el('label', { class: 'fam-label', for: 'new-username' }, 'Username', username, usernameHelp)),
    el('div', { class: 'fam-label' }, 'What they can do', segmented(presets, preset, function (v) { preset = v; presetHelp.textContent = presetWords(v); }, 'Plan'), presetHelp),
    rowsCard([setRow('Allow listening away from home', 'On by default. Off keeps their links and apps to your home network.', away.node)]),
    el('div', { class: 'fam-label' }, 'Shared music they see', libraries),
    error);
    F.openSheet('Add someone', form, { side: true, sub: 'They get a link to choose a password, then sign in on any app.', foot: [el('button', { class: 'btn btn-ghost', type: 'button', onclick: F.closeSheet }, 'Cancel'), submit] });
    displayName.focus();
  }

  async function editMemberSheet(m) {
    var preset = m.preset;
    var values = Object.assign({}, m.abilities);
    var display = el('input', { class: 'set-input', id: 'edit-name', value: m.displayName });
    var fields = el('div', { class: 'fam-stack' });
    // While their music goes to the shared library the storage limit, which measures their own
    // library, is not used, and a member who sees only some shared libraries may not see it.
    var storage = null;
    var sharedWarning = el('p', { class: 'notice notice-warn fam-gap', role: 'status', hidden: true },
      'They don’t see every shared library, so songs that go there may not show up for them.');
    var libraries = await librariesPicker(m.sharedLibraries, function () { syncShared(); });
    var syncShared = function () {
      var shared = values.musicGoesTo === 'Shared';
      sharedWarning.hidden = !(shared && !libraries.seesEvery());
      if (!storage) return;
      storage.input.disabled = shared;
      storage.help.textContent = shared ? 'Not used while their music goes to the shared library.' : storage.words;
    };
    var presetHelp = el('p', { class: 'fam-help' }, presetWords(preset));
    var drawFields = function () {
      F.clear(fields);
      storage = null;
      ABILITY_GROUPS.forEach(function (group) {
        if (group.owner && session.role !== 'Owner') return;
        var rows = group.fields.map(function (f) {
          var control;
          if (f.kind === 'switch') {
            var sw = switchControl(values[f.key], f.title, function () { values[f.key] = sw.input.checked; });
            control = sw.node;
          } else if (f.kind === 'number') {
            control = el('input', { class: 'set-input fam-number', type: 'number', min: 0, step: 1, value: values[f.key], inputmode: 'numeric', 'aria-label': f.title, oninput: function () { values[f.key] = Math.max(0, parseInt(control.value, 10) || 0); } });
          } else {
            control = el('select', { class: 'set-input fam-select', 'aria-label': f.title, onchange: function () { values[f.key] = control.value; syncShared(); } },
              f.options.map(function (o) { return el('option', { value: o[0] }, o[1]); }));
            control.value = values[f.key];
          }
          var row = setRow(f.title, f.help, control);
          if (f.key === 'addToLibrary') F.append(row.querySelector('.set-info'), outsideNote('editor'));
          if (f.key === 'storageLimitGb') storage = { input: control, help: row.querySelector('.set-info-d'), words: f.help };
          return row;
        });
        fields.appendChild(el('div', { class: 'fam-group' }, el('h3', { class: 'fam-group-title' }, group.title), rowsCard(rows)));
      });
      syncShared();
    };
    drawFields();
    var presets = [['Listener', 'Listener'], ['Member', 'Member'], ['Kid', 'Kid']];
    if (session.role === 'Owner' || m.preset === 'CoAdmin') presets.push(['CoAdmin', 'Co-admin']);
    var error = el('p', { class: 'field-error', role: 'alert' });
    var save = el('button', { class: 'btn btn-primary', type: 'submit', form: 'edit-member' }, 'Save');
    var form = el('form', { class: 'fam-form', id: 'edit-member', onsubmit: async function (e) {
      e.preventDefault();
      var base = PRESET_ABILITIES[preset] || {};
      var edits = {};
      ABILITY_FIELDS.forEach(function (f) {
        if (values[f.key] !== base[f.key]) edits[f.key] = values[f.key];
      });
      save.disabled = true;
      var r = await api('PUT', '/members/' + encodeURIComponent(m.username), {
        displayName: display.value.trim(),
        preset: preset,
        edits: edits,
        sharedLibraries: libraries.value()
      });
      save.disabled = false;
      if (!r.ok) { error.textContent = F.errorOf(r); return; }
      F.closeSheet();
      F.toast('Saved');
      refreshFamily();
    } },
    el('label', { class: 'fam-label', for: 'edit-name' }, 'Name', display),
    el('div', { class: 'fam-label' }, 'Start from a plan', segmented(presets, preset, function (v) {
      preset = v;
      presetHelp.textContent = presetWords(v);
      values = Object.assign({}, PRESET_ABILITIES[v]);
      drawFields();
    }, 'Plan'), presetHelp),
    fields,
    el('div', { class: 'fam-group' }, el('h3', { class: 'fam-group-title' }, 'Shared music they see'), libraries, sharedWarning),
    el('p', { class: 'fam-help' }, 'Outside songs stream at about 128 to 160 kbps whatever the limits say.'),
    error);
    F.openSheet('Edit ' + m.displayName, form, { side: true, sub: 'Choose a plan, then change any ability. Each one says what it does.', foot: [el('button', { class: 'btn btn-ghost', type: 'button', onclick: F.closeSheet }, 'Cancel'), save] });
  }

  function removeSheet(m) {
    var files = 'keep';
    var keepAccount = switchControl(false, 'Keep their account and password');
    var confirmInput = el('input', { class: 'set-input', id: 'confirm-name', autocapitalize: 'none', spellcheck: 'false', autocomplete: 'off' });
    var error = el('p', { class: 'field-error', role: 'alert' });
    var button = el('button', { class: 'btn btn-primary btn-destructive', type: 'submit', form: 'remove-member', disabled: true }, 'Remove ' + m.displayName);
    confirmInput.addEventListener('input', function () { button.disabled = confirmInput.value.trim().toLowerCase() !== m.username.toLowerCase(); });
    var choices = [
      ['keep', 'Keep them aside', 'Songs only they had are kept in a folder for you.'],
      ['promote', 'Add to shared', 'Everyone can play them.'],
      ['delete', 'Delete them', 'Songs only they had go to Octo’s trash.']
    ];
    var help = el('p', { class: 'fam-help' }, choices[0][2]);
    var cancel = el('button', { class: 'btn btn-ghost', type: 'button', onclick: F.closeSheet }, 'Cancel');
    var form = el('form', { class: 'fam-form', id: 'remove-member', onsubmit: async function (e) {
      e.preventDefault();
      button.disabled = true;
      cancel.disabled = true;
      var r = await api('DELETE', '/members/' + encodeURIComponent(m.username), { confirm: confirmInput.value.trim(), files: files, keepAccount: keepAccount.input.checked });
      button.disabled = false;
      cancel.disabled = false;
      var refused = r.status === 503 ? 'Octo couldn’t finish that. Nothing is lost; try again.' : !r.ok && r.status !== 404 ? F.errorOf(r) : '';
      if (refused && !stillOpen(sheet, form)) return F.toast(refused, true);
      if (refused) {
        error.textContent = refused;
        if (r.status === 503) button.textContent = 'Try again';
        return;
      }
      if (stillOpen(sheet, form)) F.closeSheet();
      F.toast(r.status === 202 ? 'Still moving ' + m.displayName + '’s songs. They’ll be off the list when it’s done.' : m.displayName + ' is no longer in the family.');
      refreshFamily();
    } },
    el('div', { class: 'fam-label' }, 'Their songs', segmented(choices.map(function (c) { return [c[0], c[1]]; }), files, function (v) {
      files = v;
      help.textContent = choices.filter(function (c) { return c[0] === v; })[0][2];
    }, 'Their songs'), help),
    rowsCard([setRow('Keep their account and password', 'Their apps keep signing in with the password they chose, outside the family. Off deletes their account.', keepAccount.node)]),
    el('label', { class: 'fam-label', for: 'confirm-name' }, 'Type ' + m.username + ' to confirm', confirmInput),
    error);
    var sheet = F.openSheet('Remove ' + m.displayName + '?', form, { sub: 'Their devices, family settings and own library are removed. Shared music is not touched.', foot: [cancel, button] });
    confirmInput.focus();
  }

  // ── Family: requests to approve, all devices, playlists, activity ────────────────────
  async function viewInbox(main) {
    var filter = (/[?&]state=([A-Za-z]+)/.exec(location.hash) || [])[1] || 'Pending';
    var replies = await Promise.all([
      api('GET', '/requests' + (filter === 'All' ? '' : '?state=' + filter)),
      session.manager ? api('GET', '/members') : Promise.resolve({ ok: false })
    ]);
    if (!replies[0].ok) return failed(main, replies[0]);
    var members = replies[1].ok ? replies[1].data : [];
    var fullFor = function (request) {
      var m = members.filter(function (x) { return x.username === request.username; })[0];
      if (!m || !m.storageLimitGb) return null;
      var limit = m.storageLimitGb * 1e9;
      if (m.storageUsedBytes < limit) return null;
      return 'Their library is full (' + F.bytes(m.storageUsedBytes) + ' of ' + m.storageLimitGb + ' GB). Approving adds more anyway.';
    };
    var list = el('ul', { class: 'fam-list' });
    replies[0].data.forEach(function (request) {
      list.appendChild(requestRow(request, { fullFor: fullFor, decide: async function (r, approve, note) {
        var answer = await api('POST', '/requests/' + encodeURIComponent(r.id) + (approve ? '/approve' : '/decline'), { note: note });
        if (!answer.ok) return F.toast(F.errorOf(answer), true);
        F.toast(approve ? 'Approved' : 'Declined');
        session.pending = Math.max(0, (session.pending || 1) - 1);
        route();
      } }));
    });
    var filters = segmented([['Pending', 'Waiting'], ['Approved', 'Approved'], ['Done', 'Done'], ['Declined', 'Declined'], ['Failed', 'Failed'], ['All', 'All']], filter, function (v) {
      location.hash = '#/inbox?state=' + v;
    }, 'Show');
    F.clear(main);
    F.append(main, [
      pageHeader('checkCircle', 'Requests to approve', 'Copies family members asked for. Approve or decline, with a note if you like; they hear what you decide.'),
      outsideWords('inbox') ? el('p', { class: 'notice fam-gap', role: 'status' }, outsideWords('inbox')) : null,
      el('div', { class: 'fam-toolbar' }, filters),
      card(null, null, null, replies[0].data.length ? list
        : empty('checkCircle', filter === 'Pending' ? 'Nothing is waiting for you. New requests show up here, and in your notifications.' : 'Nothing here.'))
    ]);
  }

  async function viewAllDevices(main) {
    var replies = await Promise.all([api('GET', '/devices'), api('GET', '/members')]);
    if (!replies[0].ok) return failed(main, replies[0]);
    var members = {};
    (replies[1].ok ? replies[1].data : []).forEach(function (m) { members[m.username.toLowerCase()] = true; });
    var list = el('ul', { class: 'fam-list' });
    replies[0].data.forEach(function (d) {
      var member = members[String(d.username || '').toLowerCase()];
      list.appendChild(deviceRow(d, { owner: true, forget: member ? '/devices/' : null, after: function () { viewAllDevices(main); } }));
    });
    F.clear(main);
    F.append(main, [
      pageHeader('plugs', 'All devices', 'Every family member’s devices, and the apps Octo has seen for everyone else. Octo adds them as they sign in.'),
      card(null, null, null, replies[0].data.length ? list : empty('plugs', 'No devices yet. They show up here as members sign in on their apps.', el('a', { class: 'btn', href: '#/members' }, 'Open members'))),
      el('p', { class: 'fam-help fam-gap' }, 'Remove from list only tidies the list. To sign a member out everywhere, reset their password on Members.')
    ]);
  }

  async function viewPlaylists(main) {
    var reply = await api('GET', '/playlists');
    if (!reply.ok) return failed(main, reply);
    var list = el('ul', { class: 'fam-list' });
    reply.data.forEach(function (p) {
      var mine = p.createdBy && p.createdBy.toLowerCase() === session.username.toLowerCase();
      var side = el('div', { class: 'fam-row-side' });
      if (session.manager) {
        var approve = switchControl(p.approveAdditions, 'Approve additions to ' + p.name, async function () {
          var r = await api('PUT', '/playlists/' + encodeURIComponent(p.id), { approveAdditions: approve.input.checked });
          if (!r.ok) { approve.input.checked = !approve.input.checked; return F.toast(F.errorOf(r), true); }
          F.toast(approve.input.checked ? 'Additions wait for approval' : 'Anyone can add');
        });
        side.appendChild(el('span', { class: 'fam-inline-switch' }, el('span', { class: 'fam-row-meta' }, 'Approve additions'), approve.node));
      }
      if (session.manager || mine) {
        side.appendChild(el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: async function () {
          var name = window.prompt('New name', p.name);
          if (!name || !name.trim()) return;
          var r = await api('PUT', '/playlists/' + encodeURIComponent(p.id), { name: name.trim() });
          if (!r.ok) return F.toast(F.errorOf(r), true);
          viewPlaylists(main);
        } }, 'Rename'));
      }
      if (session.manager) {
        side.appendChild(el('button', { class: 'btn btn-sm btn-ghost btn-danger', type: 'button', onclick: async function () {
          if (!confirmIn('Delete the family playlist ' + p.name + '? The songs stay in the library.')) return;
          var r = await api('DELETE', '/playlists/' + encodeURIComponent(p.id));
          if (!r.ok) return F.toast(F.errorOf(r), true);
          viewPlaylists(main);
        } }, 'Delete'));
      }
      list.appendChild(el('li', { class: 'fam-row stack' },
        el('span', { class: 'fam-row-ico', 'aria-hidden': 'true' }, F.icon('playlist')),
        el('div', { class: 'fam-row-main' },
          el('div', { class: 'fam-row-title' }, p.name),
          el('div', { class: 'fam-row-meta' }, p.songCount + (p.songCount === 1 ? ' song' : ' songs') + ' · made by ' + p.createdBy)),
        side));
    });
    var name = el('input', { class: 'set-input', placeholder: 'Road trip', 'aria-label': 'Playlist name' });
    var canEdit = !session.abilities || session.abilities.familyPlaylistsEdit;
    var create = canEdit ? el('form', { class: 'set-inline fam-create', onsubmit: async function (e) {
      e.preventDefault();
      if (!name.value.trim()) { name.focus(); return; }
      var r = await api('POST', '/playlists', { name: name.value.trim() });
      if (!r.ok) return F.toast(F.errorOf(r), true);
      F.toast('Made ' + r.data.name);
      viewPlaylists(main);
    } }, name, el('button', { class: 'btn btn-primary', type: 'submit' }, F.icon('plus'), 'Make a playlist')) : null;
    F.clear(main);
    F.append(main, [
      pageHeader('playlist', 'Family playlists', 'Playlists everyone in the family sees and can add to from any app.'),
      card(null, null, null, create,
        reply.data.length ? list : empty('playlist', canEdit ? 'No family playlists yet. Name one above, then add songs to it from any app.' : 'No family playlists yet.'))
    ]);
  }

  function stat(n, words) {
    return el('div', { class: 'fam-stat' }, el('span', { class: 'fam-stat-n' }, n), el('span', { class: 'fam-row-meta' }, words));
  }

  async function viewActivity(main) {
    var reply = await api('GET', '/load');
    if (!reply.ok) return failed(main, reply);
    var load = reply.data;
    var streams = el('ul', { class: 'fam-list' });
    load.streams.forEach(function (s) {
      streams.appendChild(el('li', { class: 'fam-row' },
        el('span', { class: 'fam-row-ico', 'aria-hidden': 'true' }, F.icon('radio')),
        el('div', { class: 'fam-row-main' },
          el('div', { class: 'fam-row-title' }, s.songTitle || 'A song'),
          el('div', { class: 'fam-row-meta' }, s.username + ' · ' + s.device)),
        el('div', { class: 'fam-row-side' }, placeBadge(s.place), badge(s.kbps ? s.kbps + ' kbps' : 'Original'))));
    });
    var queue = el('ul', { class: 'fam-list' });
    load.queue.forEach(function (q) {
      queue.appendChild(el('li', { class: 'fam-row' }, el('div', { class: 'fam-row-main' }, el('div', { class: 'fam-row-title' }, q.username)), el('div', { class: 'fam-row-side' }, badge(q.waiting + ' waiting'))));
    });
    // The helper's slots, or a plain note when it did not answer (never zeros it did not say).
    var shim = load.shim;
    var helper = shim
      ? [stat(String(shim.active), 'Outside songs streaming'), stat(shim.limit ? shim.ytdlpRunning + ' of ' + shim.limit : String(shim.ytdlpRunning), 'Lookups running')]
      : el('div', { class: 'fam-stat' }, el('strong', null, 'The YouTube helper did not answer'), el('span', { class: 'fam-row-meta' }, 'Outside songs and lookups'));
    F.clear(main);
    F.append(main, [
      pageHeader('drives', 'Activity', 'How busy the server is right now: who is playing, what is downloading, and how much is going out.'),
      card(null, null, null, el('div', { class: 'fam-stats' },
        stat(String(load.streams.length), 'Streams playing'),
        helper,
        stat(load.uploadKbps + ' kbps', 'Sent out now'))),
      el('div', { class: 'fam-grid two' },
        card('Playing now', null, null, load.streams.length ? streams : empty('radio', 'Nothing is playing right now.')),
        card('Downloads waiting', null, null, load.queue.length ? queue : empty('tray', 'No downloads waiting.')))
    ]);
  }

  // ── The invite popup ─────────────────────────────────────────────────────────────────
  // Who it is for and how long the link works at the top; whether they listen away from home;
  // the two ways side by side (stacked on narrow screens), the QR code for someone here and the
  // link for someone somewhere else; what happens next; and a footer with Done.

  function doneButton() {
    return el('button', { class: 'btn btn-primary fam-done', type: 'button', onclick: F.closeSheet }, 'Done');
  }

  function footer(pop, left, right) {
    F.clear(pop.foot);
    F.append(pop.foot, [el('div', { class: 'fam-pop-foot-left' }, left), el('div', { class: 'fam-pop-foot-right' }, right)]);
  }

  function subLine(pop, parts, icon) {
    pop.sub.className = 'fam-pop-sub';
    F.clear(pop.sub);
    F.append(pop.sub, [el('span', { class: 'fam-sub-ico', 'aria-hidden': 'true' }, F.icon(icon || 'clock'))].concat(parts));
  }

  function way(title, content) {
    return el('section', { class: 'fam-way' }, el('h3', { class: 'fam-way-title' }, title), content);
  }

  function qrPanel(link, name) {
    return el('figure', { class: 'fam-qr-panel' },
      el('h3', { class: 'fam-way-title' }, name + ' is here with you'),
      F.qrCard(link),
      el('figcaption', null, name + ' scans this with their phone camera.'));
  }

  function farPanel(answer, choice, link, name, regenerate) {
    var row = F.linkRow(link, 'Copy the link', { title: 'Join my Octo family', text: 'Your sign-in link for Octo:' });
    var line = function (words) { return el('p', { class: 'fam-pop-line' }, words); };
    if (choice !== 'home') return way(name + ' is somewhere else', [line('Send this link in a message.'), row]);
    if (answer.awayAllowed === false) return way('Send ' + name + ' a link', [line(name + ' can listen only on your home Wi-Fi, so this link works there.'), row]);
    if (answer.anywhereAvailable) return way('Send ' + name + ' a link', [line('It opens only on your home Wi-Fi. Pick “Yes, anywhere” to send one that works from anywhere.'), row]);
    return way('Send ' + name + ' a link', [line('It opens only on your home Wi-Fi.'), row, addressBlock(regenerate)]);
  }

  // A grey stand-in for the QR code and the link while Octo answers.
  function skeleton() {
    return el('div', { class: 'fam-pair', 'aria-busy': 'true' },
      el('div', { class: 'fam-qr-panel', 'aria-hidden': 'true' },
        el('span', { class: 'fam-skel fam-skel-label', style: 'width:70px;height:12px' }),
        el('div', { class: 'fam-qr-tile fam-skel' }),
        el('span', { class: 'fam-skel', style: 'width:150px;height:12px' })),
      el('div', { class: 'fam-pair-info', 'aria-hidden': 'true' },
        el('div', { class: 'fam-way' }, el('span', { class: 'fam-skel', style: 'width:180px;height:12px' }), el('div', { class: 'fam-skel fam-skel-row' })),
        el('div', { class: 'fam-way' }, el('span', { class: 'fam-skel', style: 'width:220px;height:12px' }), el('span', { class: 'fam-skel', style: 'width:200px;height:12px' }))),
      el('p', { class: 'visually-hidden' }, 'Loading'));
  }

  // One plain line and a retry button, with Octo's reason under it when it gave one.
  function errorLine(line, reply, retry) {
    var reason = reply && reply.data && reply.data.error;
    return el('div', { class: 'fam-pop-error', role: 'alert' },
      el('span', { class: 'fam-pop-error-ico' }, F.icon('warning')),
      el('div', { class: 'fam-pop-error-text' },
        el('p', { class: 'fam-pop-error-line' }, line),
        reason ? el('p', { class: 'fam-help' }, reason) : null),
      el('button', { class: 'btn btn-sm', type: 'button', onclick: retry }, F.icon('retry'), 'Retry'));
  }

  function hostOf(url) {
    try { return new URL(url).host; } catch (e) { return url || ''; }
  }

  var whereCount = 0;

  // Whether they listen away from home: two equal options, Yes, anywhere and Only at home, the
  // chosen one filled with a check, and one line under them saying what it uses. Anywhere is hidden for
  // someone who may not listen away; without an outside address it stays choosable, marked
  // with an info icon, and asks for one.
  function linkChoice(answer, choice, onPick, forName) {
    var homeBase = (answer.servers && answer.servers.home) || (answer.links && answer.links.home) || answer.server || '';
    var uses = el('p', { class: 'fam-where-uses' },
      F.icon(choice === 'anywhere' ? 'globe' : 'house'),
      el('span', null, choice === 'anywhere'
        ? (answer.anywhereAvailable ? 'Uses ' + answer.publicUrl : 'Needs your outside address first')
        : answer.awayAllowed === false ? 'Uses your home network (' + hostOf(homeBase) + ')'
          : forName + '’s link and app use your home address, so they work only on your home Wi-Fi.'));
    if (answer.awayAllowed === false) {
      return el('div', { class: 'fam-where-wrap' },
        el('p', { class: 'fam-choice-note' }, F.icon('house'),
          el('span', null, 'At home only: ' + (forName || 'this account') + ' does not listen away from home.')),
        uses);
    }
    var id = 'fam-where-' + (++whereCount);
    var options = [['anywhere', 'Yes, anywhere', 'globe'], ['home', 'Only at home', 'house']];
    var buttons = [];
    var group = el('div', { class: 'fam-where', role: 'radiogroup', 'aria-labelledby': id });
    options.forEach(function (option, i) {
      var on = option[0] === choice;
      var missing = option[0] === 'anywhere' && !answer.anywhereAvailable;
      var button = el('button', {
        type: 'button',
        class: 'fam-where-opt' + (on ? ' on' : ''),
        role: 'radio',
        'aria-checked': on ? 'true' : 'false',
        tabindex: on ? '0' : '-1',
        onclick: function () { if (!on) onPick(option[0]); },
        onkeydown: function (e) {
          var step = e.key === 'ArrowRight' || e.key === 'ArrowDown' ? 1 : e.key === 'ArrowLeft' || e.key === 'ArrowUp' ? -1 : 0;
          if (!step) return;
          e.preventDefault();
          var next = options[(i + step + options.length) % options.length][0];
          onPick(next);
          requestAnimationFrame(function () {
            var again = document.querySelector('dialog[open] .fam-where-opt[aria-checked="true"]');
            if (again) again.focus();
          });
        }
      },
      F.icon(option[2]),
      el('span', { class: 'fam-where-text' }, option[1]),
      missing ? el('span', { class: 'fam-where-info', title: 'Needs your outside address' }, F.icon('info'), el('span', { class: 'visually-hidden' }, ', needs your outside address')) : null,
      el('span', { class: 'fam-where-check', 'aria-hidden': 'true' }, F.icon('check')));
      buttons.push(button);
      group.appendChild(button);
    });
    return el('div', { class: 'fam-where-wrap' },
      el('p', { class: 'fam-where-label', id: id }, 'Will ' + forName + ' listen away from home too?'),
      group,
      uses);
  }

  function addressBlock(regenerate) {
    return el('section', { class: 'fam-needs-address' },
      el('h3', { class: 'fam-needs-title' }, F.icon('globe'), 'Set your outside address first'),
      el('p', { class: 'fam-help' }, 'Links that work anywhere use the address people reach Octo at from outside, through your reverse proxy or tunnel.'),
      session.owner
        ? el('div', { class: 'fam-stack' },
          el('div', null, el('a', { class: 'btn btn-sm', href: dashboardLink(OUTSIDE_ADDRESS), target: '_blank', rel: 'noopener' }, F.icon('out'), 'Set it on Music server')),
          addressField(function (url, words) { if (url && regenerate) regenerate(words); }))
        : el('p', { class: 'fam-help' }, 'Ask whoever runs this server to set its outside address.'));
  }

  function pickDefault(answer) {
    return answer.anywhereAvailable ? 'anywhere' : 'home';
  }

  // Reset password: after a plain confirmation, the member's password stops working at once and
  // the invite popup shows their new sign-in link.
  async function resetPassword(m) {
    if (!confirmIn('Reset ' + m.displayName + '’s password? The one they use now stops working at once, on every app. They get a new link to choose another.')) return;
    var r = await api('POST', '/members/' + encodeURIComponent(m.username) + '/reset', {});
    if (!r.ok) return F.toast(F.errorOf(r), true);
    inviteDialog(Object.assign({}, m, { needsPassword: false }), r.data, true);
    refreshFamily();
  }

  // Invite a member, or (`reset`) show a member's new sign-in link after a password reset.
  // `answer` is a link already in hand; without one the dialog asks for one. Send a new link
  // ends the one shown before it.
  function inviteDialog(m, answer, reset) {
    var name = m.displayName;
    var pop = F.openDialog({ wide: true, avatar: name });
    var done = doneButton();
    var turn = 0;
    var choice = null;
    var current = null;
    var flash = null;
    pop.title.textContent = reset ? 'New sign-in link for ' + name : 'Invite ' + name;
    var again = el('button', { class: 'btn btn-ghost', type: 'button', onclick: function () { load(); } }, F.icon('retry'), 'Send a new link');
    footer(pop, again, done);
    pop.onClose(function () { if (currentView() === 'overview') route(); });

    function lifetime(days) {
      days = Number(days) || 7;
      return 'The link works once and expires in ' + (days === 1 ? '1 day' : days + ' days');
    }

    function draw(data) {
      current = data;
      if (!choice || (choice === 'anywhere' && data.awayAllowed === false)) choice = pickDefault(data);
      subLine(pop, [lifetime(data.inviteDays)]);
      var link = (data.links && data.links[choice]) || data.inviteLink;
      var regenerate = function (words) { flash = words; load(); };
      var top = el('div', { class: 'fam-pop-top' },
        linkChoice(data, choice, function (v) { choice = v; draw(current); }, name),
        flash ? el('p', { class: 'inline-note ok' }, F.icon('check'), flash) : null);
      flash = null;
      F.clear(pop.body);
      if (choice === 'anywhere' && !data.anywhereAvailable) {
        F.append(pop.body, [top, addressBlock(regenerate)]);
        return;
      }
      F.append(pop.body, [top,
        el('div', { class: 'fam-pair' }, qrPanel(link, name), el('div', { class: 'fam-pair-info' }, farPanel(data, choice, link, name, regenerate))),
        el('p', { class: 'fam-pop-line' }, reset
          ? name + ' picks a new password, then signs in again on each app.'
          : name + ' picks a name and password, gets the Octo app, then sees how to bring their music.')]);
    }

    async function load() {
      var mine = ++turn;
      again.disabled = true;
      pop.sub.textContent = 'Making a link';
      F.clear(pop.body).appendChild(skeleton());
      var r = await api('POST', '/members/' + encodeURIComponent(m.username) + (reset ? '/reset' : '/invite'), {});
      if (!pop.isOpen() || mine !== turn) return;
      again.disabled = false;
      if (!r.ok) {
        pop.sub.textContent = '';
        F.clear(pop.body).appendChild(errorLine('Couldn’t make a link. Try again.', r, load));
        return;
      }
      draw(r.data);
    }

    if (answer) draw(answer);
    else load();
    done.focus();
  }

  // ── Listening ────────────────────────────────────────────────────────────────────────
  // Drawn by /admin/listening.js, the dashboard's own Listening page: a member's plays, or
  // everyone's for the people who manage the family.
  var listeningPage = null;

  function mountListening(main, everyone) {
    var holder = el('div', { class: 'fam-listening' });
    F.clear(main).appendChild(holder);
    if (!window.OctoListening) {
      holder.appendChild(el('p', { class: 'notice notice-error', role: 'alert' }, 'Listening could not load. Reload the page to try again.'));
      return;
    }
    listeningPage = window.OctoListening.mount(holder, {
      title: everyone ? 'Everyone\u2019s listening' : 'Listening',
      canSeeEveryone: everyone,
      cover: function (item) {
        var id = item.coverId || item.songId;
        return id ? '/api/family/cover/' + encodeURIComponent(id) + '?size=160' : '';
      },
      fetch: async function (days, user) {
        var path = (everyone ? '/listening' : '/me/listening') + '?range=' + days;
        if (everyone && user) path += '&user=' + encodeURIComponent(user);
        var reply = await api('GET', path);
        return { ok: reply.ok, status: reply.status, data: reply.data, error: F.errorOf(reply) };
      }
    });
  }

  function viewListening(main) {
    mountListening(main, false);
  }

  function viewEveryoneListening(main) {
    mountListening(main, true);
  }

  // ── Routing ──────────────────────────────────────────────────────────────────────────
  var VIEWS = {
    overview: viewOverview,
    devices: viewDevices,
    requests: viewRequests,
    saved: viewSaved,
    library: viewLibrary,
    import: viewImport,
    ready: viewReady,
    quality: viewQuality,
    account: viewAccount,
    members: viewMembers,
    inbox: viewInbox,
    'all-devices': viewAllDevices,
    playlists: viewPlaylists,
    activity: viewActivity,
    listening: viewListening,
    'everyone-listening': viewEveryoneListening
  };

  function allowed(view) {
    var nav = navFor(session);
    return nav.you.concat(nav.family).indexOf(view) >= 0;
  }

  async function route() {
    if (!session) return;
    var view = currentView();
    if (!VIEWS[view] || !allowed(view)) view = defaultView(session);
    if (listeningPage) {
      listeningPage.destroy();
      listeningPage = null;
    }
    var main = frame(view);
    document.title = (VIEWS_INFO[view] ? VIEWS_INFO[view][0] + ' · ' : '') + 'Octo Family';
    await VIEWS[view](main);
    var heading = main.querySelector('h1');
    if (heading && (document.activeElement === document.body || !document.activeElement)) heading.focus({ preventScroll: true });
  }

  async function start() {
    var reply = await api('GET', '/session');
    if (reply.status === 401) return renderSignIn();
    if (!reply.ok) return renderSignIn(F.errorOf(reply));
    session = reply.data;
    session.pending = 0;
    if (session.familyEnabled) {
      var me = await api('GET', '/me');
      if (me.ok) {
        session.abilities = me.data.abilities;
        session.outsideMusic = me.data.outsideMusic;
      }
      if (session.approver) {
        var waiting = await api('GET', '/requests?state=Pending');
        if (waiting.ok) session.pending = waiting.data.length;
      }
    }
    route();
  }

  // The dashboard's "Open Family" hands its admin over with a single-use token in the
  // fragment: it is exchanged for the page's own sign-in, then cleared from the address bar.
  async function handoff() {
    var match = /[#&]handoff=([^&]+)/.exec(location.hash);
    if (!match) return;
    history.replaceState(null, '', location.pathname + location.search);
    var reply = await api('POST', '/handoff', { token: decodeURIComponent(match[1]) });
    if (!reply.ok && reply.status !== 401) F.toast(F.errorOf(reply), true);
  }

  // An invite link (or an old pairing link) opened here goes to the join page.
  if (/invite=/.test(location.hash) || /[#&]c=\d/.test(location.hash)) {
    location.replace('/family/join' + location.hash);
    return;
  }
  window.addEventListener('hashchange', function () { F.closeSheet(); closeDrawer(); route(); });
  handoff().then(start);
})();
