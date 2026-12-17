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
    Owner: 'family.role.owner',
    CoAdmin: 'family.role.co_admin',
    Member: 'family.role.member',
    Listener: 'family.role.listener',
    Kid: 'family.role.kid',
    Unmanaged: 'family.role.unmanaged'
  };

  var PRESETS = {
    CoAdmin: 'family.preset.co_admin',
    Member: 'family.preset.member',
    Listener: 'family.preset.listener',
    Kid: 'family.preset.kid'
  };

  var OUTSIDE_WORDS = {
    StreamOnly: {
      preset: 'family.outside.stream_only.preset',
      editor: 'family.outside.stream_only.editor',
      requests: 'family.outside.stream_only.requests',
      inbox: 'family.outside.stream_only.inbox'
    },
    Off: {
      preset: 'family.outside.off.preset',
      editor: 'family.outside.off.editor',
      requests: 'family.outside.off.requests',
      inbox: 'family.outside.off.inbox',
      plan: 'family.outside.off.plan',
      saved: 'family.outside.off.saved'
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
    { title: 'family.ability.group.listening', fields: [
      { key: 'away', title: 'family.ability.away.title', help: 'family.ability.away.help', kind: 'switch' },
      { key: 'streamCap', title: 'family.ability.stream_cap.title', help: 'family.ability.stream_cap.help', kind: 'number' },
      { key: 'awayCap', title: 'family.ability.away_cap.title', help: 'family.ability.away_cap.help', kind: 'number' },
      { key: 'devicesAtOnce', title: 'family.ability.devices_at_once.title', help: 'family.ability.devices_at_once.help', kind: 'number' },
      { key: 'offlineCopies', title: 'family.ability.offline_copies.title', help: 'family.ability.offline_copies.help', kind: 'switch' },
      { key: 'downloadFiles', title: 'family.ability.download_files.title', help: 'family.ability.download_files.help', kind: 'switch' },
      { key: 'cleanOnly', title: 'family.ability.clean_only.title', help: 'family.ability.clean_only.help', kind: 'switch' }
    ] },
    { title: 'family.ability.group.adding', fields: [
      { key: 'addToLibrary', title: 'family.ability.add_to_library.title', help: 'family.ability.add_to_library.help', kind: 'choice',
        options: [['Direct', 'family.ability.add_to_library.direct'], ['Request', 'family.ability.add_to_library.request'], ['SaveOnly', 'family.ability.add_to_library.save_only']] },
      { key: 'musicGoesTo', title: 'family.ability.music_goes_to.title', help: 'family.ability.music_goes_to.help', kind: 'choice',
        options: [['Own', 'family.ability.music_goes_to.own'], ['Shared', 'family.ability.music_goes_to.shared']] },
      { key: 'requestQuality', title: 'family.ability.request_quality.title', help: 'family.ability.request_quality.help', kind: 'choice',
        options: [['Best', 'family.ability.request_quality.best'], ['Flac', 'family.ability.request_quality.flac'], ['Mp3', 'family.ability.request_quality.mp3']] },
      { key: 'autoApprove', title: 'family.ability.auto_approve.title', help: 'family.ability.auto_approve.help', kind: 'switch' },
      { key: 'instantFromFamily', title: 'family.ability.instant_from_family.title', help: 'family.ability.instant_from_family.help', kind: 'switch' },
      { key: 'importPlaylists', title: 'family.ability.import_playlists.title', help: 'family.ability.import_playlists.help', kind: 'switch' }
    ] },
    { title: 'family.ability.group.sharing', fields: [
      { key: 'share', title: 'family.ability.share.title', help: 'family.ability.share.help', kind: 'switch' },
      { key: 'familyPlaylistsEdit', title: 'family.ability.family_playlists_edit.title', help: 'family.ability.family_playlists_edit.help', kind: 'switch' }
    ] },
    { title: 'family.ability.group.limits', fields: [
      { key: 'weeklyRequestLimit', title: 'family.ability.weekly_request_limit.title', help: 'family.ability.weekly_request_limit.help', kind: 'number' },
      { key: 'storageLimitGb', title: 'family.ability.storage_limit_gb.title', help: 'family.ability.storage_limit_gb.help', kind: 'number' }
    ] },
    { title: 'family.ability.group.managing', owner: true, fields: [
      { key: 'manageFamily', title: 'family.ability.manage_family.title', help: 'family.ability.manage_family.help', kind: 'switch' },
      { key: 'approveRequests', title: 'family.ability.approve_requests.title', help: 'family.ability.approve_requests.help', kind: 'switch' }
    ] }
  ];
  var ABILITY_FIELDS = ABILITY_GROUPS.reduce(function (all, g) { return all.concat(g.fields); }, []);

  var QUALITIES = [
    ['Original', 'family.quality.original'],
    ['High', 'family.quality.high'],
    ['Standard', 'family.quality.standard'],
    ['DataSaver', 'family.quality.data_saver']
  ];
  var QUALITY_HELP = {
    Original: 'family.quality.help.original',
    High: 'family.quality.help.high',
    Standard: 'family.quality.help.standard',
    DataSaver: 'family.quality.help.data_saver'
  };

  var STATE_WORDS = {
    Pending: ['family.state.pending', 'warn'],
    Approved: ['family.state.approved', 'accent'],
    Declined: ['family.state.declined', ''],
    Cancelled: ['family.state.cancelled', ''],
    Done: ['family.state.done', 'good'],
    Failed: ['family.state.failed', 'bad']
  };

  var IMPORT_GUIDE = {
    title: 'imports.guide.title',
    line: 'imports.guide.line',
    steps: [
      'imports.guide.step_pick',
      'imports.guide.step_sign_in',
      'imports.guide.step_export',
      'imports.guide.step_save'
    ],
    back: 'imports.guide.back_web',
    open: 'imports.guide.open',
    notNow: 'imports.guide.not_now'
  };

  var IMPORT_WORDS = {
    counts: {
      separator: 'imports.count.separator',
      all: 'imports.count.all',
      streaming: 'imports.count.streaming',
      web: 'imports.count.web',
      notStreaming: 'imports.count.not_streaming',
      notHere: 'imports.count.not_here',
      keeping: 'imports.count.keeping',
      noCopy: 'imports.count.no_copy'
    },
    card: {
      title: 'imports.keep.title',
      keepAll: 'imports.keep.keep_all',
      pickLists: 'imports.keep.pick_lists',
      ask: 'imports.keep.ask',
      stop: 'imports.keep.stop',
      pause: 'imports.keep.pause',
      resume: 'imports.keep.resume',
      own: 'imports.keep.own',
      ownNoLimit: 'imports.keep.own_no_limit',
      shared: 'imports.keep.shared',
      full: 'imports.keep.full',
      eta: 'imports.keep.eta',
      approval: 'imports.keep.approval',
      asked: 'imports.keep.asked',
      progress: 'imports.keep.progress',
      progressEta: 'imports.keep.progress_eta',
      done: 'imports.keep.done',
      doneAll: 'imports.keep.done_all',
      streamOnly: 'imports.keep.stream_only',
      keepingOff: 'imports.keep.keeping_off',
      keepingOffAsk: 'imports.keep.keeping_off_ask',
      keepingOffNoWeb: 'imports.keep.keeping_off_no_web',
      sent: 'imports.keep.sent',
      sentNoWeb: 'imports.keep.sent_no_web'
    },
    time: {
      hours: 'imports.time.hours',
      days: 'imports.time.days'
    },
    switches: {
      stream: 'imports.switch.stream',
      keep: 'imports.switch.keep'
    },
    notes: {
      kid: 'imports.note.kid'
    }
  };

  function grouped(n) {
    return F.num(n);
  }

  function etaWords(hours) {
    var h = Math.max(1, Math.ceil(Number(hours) || 0));
    if (h < 48) return F.plural(IMPORT_WORDS.time.hours, h);
    return F.plural(IMPORT_WORDS.time.days, Math.ceil(h / 24));
  }

  function cleanOnly(me) {
    return !!(me && me.abilities && me.abilities.cleanOnly);
  }

  function stillOpen(sheet, body) {
    return !!sheet && !!sheet.open && sheet.contains(body);
  }

  function qualityWord(q) {
    return q === 'Flac' ? 'FLAC' : q === 'Mp3' ? 'MP3' : F.t('family.quality.best');
  }

  function requestTitle(request) {
    return request.titleWords || request.title;
  }

  function fixIssueLabel(fix) {
    if (!fix || !fix.issue) return '';
    if (fix.issue === 'instrumental') return F.t('family.fix.instrumental');
    if (fix.issue === 'qualityGlitch') return F.t('family.fix.quality_glitch');
    if (fix.issue === 'wrongVersion') {
      var detail = {
        clean: 'family.fix.clean',
        liveOrAcoustic: 'family.fix.live_or_acoustic',
        remixOrSpeed: 'family.fix.remix_or_speed',
        differentSong: 'family.fix.different_song'
      }[fix.mismatch];
      return detail ? F.t('family.fix.wrong_version_detail', { detail: F.t(detail) }) : F.t('family.fix.wrong_version');
    }
    return String(fix.issue);
  }

  function badge(text, tone) {
    return el('span', { class: 'fam-badge' + (tone ? ' ' + tone : '') }, text);
  }

  function stateBadge(state) {
    var words = STATE_WORDS[state];
    return words ? badge(F.t(words[0]), words[1]) : badge(state, '');
  }

  function placeBadge(place) {
    return place === 'Away' ? badge(F.t('family.place.away'), 'warn') : badge(F.t('family.place.home'), 'good');
  }

  function meter(used, limitBytes, words) {
    var pct = limitBytes > 0 ? Math.min(100, Math.round((used / limitBytes) * 100)) : 0;
    var full = limitBytes > 0 && used >= limitBytes;
    return el('div', { class: 'fam-meter' },
      el('div', { class: 'fam-meter-line' },
        el('span', null, words),
        el('span', { class: 'fam-meter-n' }, limitBytes > 0 ? F.t('family.meter.of', { used: F.bytes(used), limit: F.bytes(limitBytes) }) : F.t('family.meter.no_limit', { used: F.bytes(used) }))),
      el('div', { class: 'fam-bar' + (full ? ' full' : ''), role: 'progressbar', 'aria-label': words, 'aria-valuemin': 0, 'aria-valuemax': 100, 'aria-valuenow': pct },
        el('span', { style: 'width:' + (limitBytes > 0 ? pct : 0) + '%' })));
  }

  function countMeter(used, limit, words) {
    var pct = limit > 0 ? Math.min(100, Math.round((used / limit) * 100)) : 0;
    return el('div', { class: 'fam-meter' },
      el('div', { class: 'fam-meter-line' },
        el('span', null, words),
        el('span', { class: 'fam-meter-n' }, limit > 0 ? F.t('family.meter.of', { used: Number(used) || 0, limit: Number(limit) || 0 }) : F.t('family.meter.no_limit', { used: Number(used) || 0 }))),
      el('div', { class: 'fam-bar' + (limit > 0 && used >= limit ? ' full' : ''), role: 'progressbar', 'aria-label': words, 'aria-valuemin': 0, 'aria-valuemax': 100, 'aria-valuenow': pct },
        el('span', { style: 'width:' + pct + '%' })));
  }

  function outsideWords(kind) {
    var mode = session && session.outsideMusic;
    var key = Object.prototype.hasOwnProperty.call(OUTSIDE_WORDS, mode) && OUTSIDE_WORDS[mode][kind];
    return key ? F.t(key) : '';
  }

  function outsideNote(kind) {
    var words = outsideWords(kind);
    return words ? el('div', { class: 'set-held-note' }, words) : null;
  }

  function presetWords(preset) {
    var plan = PRESETS[preset];
    return [plan ? F.t(plan) : '', outsideWords('preset')].filter(Boolean).join(' ');
  }

  // A member's abilities in plain words.
  function planLines(a) {
    var lines = [];
    var add = function (on, text) { lines.push(el('li', { class: on ? '' : 'off' }, text)); };
    var off = outsideWords('plan');
    if (off) add(false, off);
    else if (a.addToLibrary === 'Direct') add(true, F.t('family.plan.heart_direct'));
    else if (a.addToLibrary === 'Request') add(true, F.t('family.plan.heart_request'));
    else add(true, F.t('family.plan.heart_save'));
    if (a.musicGoesTo === 'Shared' && a.addToLibrary !== 'SaveOnly') add(true, F.t('family.plan.shared'));
    if (a.addToLibrary !== 'SaveOnly') {
      var ask = a.requestQuality === 'Best'
        ? (a.autoApprove ? 'family.plan.ask_best_auto' : 'family.plan.ask_best_wait')
        : a.requestQuality === 'Flac'
          ? (a.autoApprove ? 'family.plan.ask_flac_auto' : 'family.plan.ask_flac_wait')
          : (a.autoApprove ? 'family.plan.ask_mp3_auto' : 'family.plan.ask_mp3_wait');
      add(true, F.t(ask));
    }
    if (a.streamCap > 0) add(true, F.t('family.plan.stream_cap', { kbps: a.streamCap }));
    if (!a.away) add(false, F.t('family.plan.away_off'));
    else if (a.awayCap > 0) add(true, F.t('family.plan.away_cap', { kbps: a.awayCap }));
    else add(true, F.t('family.plan.away_on'));
    if (a.devicesAtOnce > 0) add(true, a.devicesAtOnce === 1 ? F.t('family.plan.devices_one') : F.plural('family.plan.devices', a.devicesAtOnce));
    add(a.offlineCopies, a.offlineCopies ? F.t('family.plan.offline_on') : F.t('family.plan.offline_off'));
    add(a.downloadFiles, a.downloadFiles ? F.t('family.plan.download_on') : F.t('family.plan.download_off'));
    add(a.share, a.share ? F.t('family.plan.share_on') : F.t('family.plan.share_off'));
    add(a.familyPlaylistsEdit, a.familyPlaylistsEdit ? F.t('family.plan.playlists_on') : F.t('family.plan.playlists_off'));
    if (a.cleanOnly) add(true, F.t('family.plan.clean_only'));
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
    overview: ['family.nav.overview', 'pulse'],
    listening: ['family.nav.listening', 'headphones'],
    devices: ['family.nav.devices', 'phone'],
    requests: ['family.nav.requests', 'tray'],
    saved: ['family.nav.saved', 'heart'],
    library: ['family.nav.library', 'folder'],
    import: ['family.nav.import', 'playlist'],
    ready: ['family.nav.ready', 'stack'],
    quality: ['family.nav.quality', 'sliders'],
    account: ['family.nav.account', 'key'],
    members: ['family.nav.members', 'users'],
    inbox: ['family.nav.inbox', 'checkCircle'],
    'all-devices': ['family.nav.all_devices', 'plugs'],
    playlists: ['family.nav.playlists', 'playlist'],
    activity: ['family.nav.activity', 'drives'],
    'everyone-listening': ['family.nav.everyone_listening', 'headphones']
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
    }, F.icon(info[1]), el('span', null, F.t(info[0])), count, count ? el('span', { class: 'visually-hidden' }, ' ', F.t('family.nav.waiting')) : null);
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
      el('div', { class: 'sidebar-nav-label' }, F.t('family.frame.you')),
      nav.you.map(function (v) { return navItem(v, view); }))];
    if (nav.family.length) {
      sections.push(el('div', { class: 'sidebar-nav-section' },
        el('div', { class: 'sidebar-nav-label' }, F.t('family.frame.family')),
        nav.family.map(function (v) { return navItem(v, view); })));
    }
    if (session.owner) {
      sections.push(el('div', { class: 'sidebar-nav-section' },
        el('div', { class: 'sidebar-nav-label' }, F.t('family.frame.server')),
        el('a', { class: 'sidebar-nav-item', href: dashboardLink('/admin/') }, F.icon('out'), el('span', null, F.t('family.frame.dashboard')))));
    }
    var main = el('main', { class: 'content', id: 'view' }, el('p', { class: 'state' }, F.t('family.frame.loading')));
    var sidebar = el('aside', { class: 'sidebar', id: 'fam-sidebar', 'aria-label': F.t('family.frame.page') },
      el('div', { class: 'sidebar-brand' },
        el('img', { src: '/Assets/octo_logo.png', alt: '', class: 'sidebar-logo' }),
        el('div', { class: 'sidebar-brand-text' },
          el('div', { class: 'sidebar-brand-name' }, F.t('family.frame.brand')),
          el('div', { class: 'sidebar-brand-tag' }, session.displayName + ' · ' + (ROLE_WORDS[session.role] ? F.t(ROLE_WORDS[session.role]) : session.role)))),
      el('nav', { class: 'sidebar-nav', 'aria-label': F.t('family.frame.sections') }, sections),
      el('div', { class: 'sidebar-footer' },
        el('div', { class: 'fam-lang' }, window.OctoI18n.globe()),
        el('button', { class: 'btn btn-ghost btn-block', type: 'button', onclick: signOut }, F.icon('signin'), el('span', null, F.t('family.frame.sign_out')))));
    var top = el('header', { class: 'fam-topbar' },
      el('button', { class: 'btn btn-ghost btn-icon', id: 'fam-menu', type: 'button', 'aria-label': F.t('family.frame.open_menu'), 'aria-controls': 'fam-sidebar', onclick: openDrawer }, F.icon('menu')),
      el('img', { src: '/Assets/octo_logo.png', alt: '', class: 'fam-topbar-logo' }),
      el('span', { class: 'fam-topbar-name' }, F.t('family.frame.brand')),
      window.OctoI18n.globe());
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
    var button = el('button', { class: 'hz-go', type: 'submit' }, F.t('family.signin.button'));
    var form = el('form', { class: 'hz-form', onsubmit: async function (e) {
      e.preventDefault();
      sign.say(error, '');
      sign.busy(form, button, F.t('family.signin.checking'));
      var reply = await api('POST', '/auth', { username: user.value.trim(), password: pass.value });
      if (reply.ok) return start();
      sign.busy(form, button, '');
      if (reply.status === 401) pass.value = '';
      sign.say(error, F.errorOf(reply), reply.status === 401 ? pass : null);
      pass.focus();
    } },
    el('div', { class: 'hz-fields hz-group' },
      F.fieldRow(F.t('family.login.username'), 'user', user),
      F.fieldRow(F.t('family.login.password'), 'lock', pass)),
    error,
    button);
    F.clear(app).appendChild(el('div', { class: 'hz' },
      F.scene(),
      el('main', { class: 'hz-stack' },
        el('div', { class: 'fam-lang' }, window.OctoI18n.globe()),
        el('h1', { class: 'hz-title' }, F.t('family.signin.title')),
        el('p', { class: 'hz-sub' }, F.t('family.signin.sub', { host: location.host })),
        form,
        el('p', { class: 'hz-help' }, el('strong', null, F.t('family.signin.forgot')), ' ', F.t('family.signin.forgot_help')),
        el('p', { class: 'hz-help' }, F.t('family.signin.who')))));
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
    var items = [{ id: 'joined', done: true, title: owner ? F.t('family.start.joined_owner', { ownerName: owner }) : F.t('family.start.joined') }];
    if (session.familyEnabled && me.abilities && me.abilities.importPlaylists) {
      var left = me.listsImported > 0 ? Number(me.songsWaiting) || 0 : 0;
      var ask = owner ? F.t('family.start.ask_owner_named', { ownerName: owner }) : F.t('family.start.ask_owner');
      items.push(left > 0
        ? { id: 'music', done: false, title: F.plural('family.start.waiting', left), desc: cleanOnly(me) ? ask : F.t('family.start.turn_on_web'), action: F.t('family.start.bring_button'), href: '#/import' }
        : { id: 'music', done: me.listsImported > 0, title: F.t('family.start.bring_title'), desc: F.t('family.start.bring_desc'), action: F.t('family.start.bring_button'), href: '#/import' });
    }
    items.push({ id: 'devices', done: devices.length >= 1, title: F.t('family.start.app_title'), desc: F.t('family.start.app_desc'), action: F.t('family.start.app_button'), href: '#/account?get' });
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
        el('button', { class: 'btn btn-ghost btn-icon', type: 'button', 'aria-label': F.t('family.start.hide'), onclick: hide }, F.icon('x')));
    }
    return el('section', { class: 'callout fam-start', 'aria-labelledby': 'fam-start-title' },
      el('div', { class: 'fam-start-head' },
        el('h2', { class: 'callout-title', id: 'fam-start-title' }, F.t('family.start.title')),
        el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: hide }, F.t('family.start.hide'))),
      el('ol', { class: 'fam-start-list' }, start.items.map(function (item) {
        var on = item === start.current;
        return el('li', { class: 'fam-start-item' + (item.done ? ' done' : '') + (on ? ' current' : ''), 'aria-current': on ? 'step' : null },
          el('span', { class: 'fam-start-mark', 'aria-hidden': 'true' }, item.done ? F.icon('check') : null),
          el('div', { class: 'fam-start-text' },
            el('div', { class: 'fam-start-title' }, item.done ? el('span', { class: 'visually-hidden' }, F.t('family.start.done'), ' ') : null, item.title),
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
      next = start ? startCard(start, session.username) : nextStep('phone', F.t('family.overview.first_app_title'), F.t('family.overview.first_app_desc'),
        el('a', { class: 'btn', href: '#/account' }, F.icon('key'), F.t('family.overview.your_login')));
    } else if (ready) {
      next = nextStep('checkCircle', requestTitle(ready) ? F.t('family.overview.ready_title', { title: requestTitle(ready) }) : F.t('family.overview.ready_title_song'), F.t('family.overview.ready_desc'),
        el('a', { class: 'btn', href: '#/requests' }, F.t('family.overview.see_requests')));
    } else if (waiting.length) {
      next = nextStep('clock', waiting.length === 1 ? F.t('family.overview.waiting_approval_one') : F.plural('family.overview.waiting_approval', waiting.length), F.t('family.overview.waiting_desc'),
        el('a', { class: 'btn', href: '#/requests' }, F.t('family.overview.see_requests')));
    } else if (limit > 0 && me.storageUsedBytes >= limit) {
      next = nextStep('warning', F.t('family.overview.full_title'), F.t('family.overview.full_desc'),
        el('a', { class: 'btn', href: '#/library' }, F.t('family.overview.open_library')));
    } else {
      next = start ? startCard(start, session.username) : nextStep('heart', F.t('family.overview.all_set_title'), F.t('family.overview.all_set_desc'),
        el('a', { class: 'btn', href: '#/saved' }, F.t('family.overview.open_saved')));
    }

    var counts = {};
    requests.forEach(function (r) { counts[r.state] = (counts[r.state] || 0) + 1; });
    var statusBadges = Object.keys(counts).map(function (state) {
      var words = STATE_WORDS[state];
      var label = words ? F.t(words[0]) : state;
      return badge(F.t('family.overview.state_count', { n: counts[state], state: label.toLowerCase() }), words ? words[1] : '');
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
      : el('p', { class: 'fam-quiet' }, F.t('family.overview.nothing_playing'));

    F.clear(main);
    F.append(main, [
      pageHeader('pulse', F.t('family.overview.hi', { name: me.displayName }), F.t('family.overview.plan_desc', { role: ROLE_WORDS[me.role] ? F.t(ROLE_WORDS[me.role]) : me.role })),
      next,
      el('div', { class: 'fam-grid three' },
        card(F.t('family.overview.space_title'), a.musicGoesTo === 'Shared' ? F.t('family.overview.space_shared') : F.t('family.overview.space_own'), null, meter(me.storageUsedBytes, limit, F.t('family.overview.space_meter')),
          limit > 0 && me.storageUsedBytes >= limit ? el('p', { class: 'fam-help fam-gap' }, F.t('family.overview.space_full')) : null),
        card(F.t('family.overview.requests_title'), a.addToLibrary === 'SaveOnly' ? outsideWords('requests') || F.t('family.overview.requests_save_only') : F.t('family.overview.requests_desc'), null,
          a.addToLibrary !== 'SaveOnly' ? countMeter(me.requestsThisWeek, a.weeklyRequestLimit, F.t('family.overview.this_week')) : null,
          statusBadges.length ? el('div', { class: 'fam-badges fam-gap' }, statusBadges) : null),
        card(F.t('family.overview.playing_title'), F.plural('family.overview.devices_signed_in', devices.length), null, nowPlaying)),
      el('div', { class: 'fam-grid two' },
        login ? loginCard(login) : null,
        card(F.t('family.overview.plan_title'), F.t('family.overview.plan_by'), null, planLines(a)))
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
      if (!confirmIn(F.plural('family.overview.approve_all_confirm', waiting.length))) return;
      approveAll.disabled = true;
      var failures = 0;
      for (var i = 0; i < waiting.length; i++) {
        var r = await api('POST', '/requests/' + encodeURIComponent(waiting[i].id) + '/approve', { note: '' });
        if (!r.ok) failures++;
      }
      session.pending = failures;
      F.toast(failures ? F.plural('family.overview.approve_failed', failures, { section: F.t(VIEWS_INFO.inbox[0]) }) : F.t('family.overview.all_approved'), failures > 0);
      route();
    } }, F.icon('check'), F.t('family.overview.approve_all'));

    var next;
    if (!members.length) {
      next = nextStep('users', F.t('family.overview.first_member_title'), F.t('family.overview.first_member_desc'),
        el('button', { class: 'btn btn-primary', type: 'button', onclick: addMemberSheet }, F.icon('plus'), F.t('family.overview.add_someone')));
    } else if (needsPassword.length) {
      next = nextStep('key', F.t('family.overview.needs_password_title', { name: needsPassword[0].displayName }), F.t('family.overview.needs_password_desc'),
        el('button', { class: 'btn btn-primary', type: 'button', onclick: function () { resetPassword(needsPassword[0]); } }, F.icon('key'), F.t('family.overview.reset_password')));
    } else if (waiting.length) {
      next = nextStep('checkCircle', waiting.length === 1 ? F.t('family.overview.waiting_you_one') : F.plural('family.overview.waiting_you', waiting.length),
        F.t('family.overview.waiting_you_desc'), el('a', { class: 'btn', href: '#/inbox' }, F.t('family.overview.review_requests')));
    } else if (!session.publicUrl) {
      next = nextStep('globe', F.t('family.overview.address_title'), F.t('family.overview.address_desc'),
        el('a', { class: 'btn', href: dashboardLink(OUTSIDE_ADDRESS) }, F.icon('out'), F.t('family.overview.address_set')));
    } else if (notJoined.length) {
      next = nextStep('send', F.t('family.overview.not_joined_title', { name: notJoined[0].displayName }), F.t('family.overview.not_joined_desc'),
        el('button', { class: 'btn', type: 'button', onclick: function () { inviteDialog(notJoined[0], null); } }, F.t('family.overview.send_link')));
    } else {
      next = nextStep('heart', F.t('family.overview.running_title'), F.t('family.overview.running_desc'),
        el('button', { class: 'btn', type: 'button', onclick: addMemberSheet }, F.icon('plus'), F.t('family.overview.add_someone')));
    }

    var playing = streams.length
      ? el('ul', { class: 'fam-list' }, streams.map(function (s) {
        return el('li', { class: 'fam-row' },
          F.avatar(nameOf(s.username)),
          el('div', { class: 'fam-row-main' },
            el('div', { class: 'fam-row-title' }, nameOf(s.username)),
            el('div', { class: 'fam-row-meta' }, [s.songTitle || F.t('family.overview.a_song'), s.device].filter(Boolean).join(' · '))),
          placeBadge(s.place));
      }))
      : empty('radio', F.t('family.overview.nobody_playing'));

    var requestList = waiting.length
      ? el('div', null,
        el('ul', { class: 'fam-list' }, waiting.slice(0, 4).map(function (r) {
          return el('li', { class: 'fam-row' },
            cover(r.coverArt, requestTitle(r)),
            el('div', { class: 'fam-row-main' },
              el('div', { class: 'fam-row-title' }, requestTitle(r) || r.target),
              el('div', { class: 'fam-row-meta' }, (r.displayName || nameOf(r.username)) + ' · ' + F.ago(r.created))));
        })),
        el('div', { class: 'fam-actions' }, approveAll, el('a', { class: 'btn btn-sm btn-ghost', href: '#/inbox' }, waiting.length > 4 ? F.plural('family.overview.see_all', waiting.length) : F.t('family.overview.one_by_one'))))
      : empty('checkCircle', F.t('family.overview.nothing_waiting'));

    var newDevices = fresh.length
      ? el('ul', { class: 'fam-list' }, fresh.slice(0, 5).map(function (d) {
        return el('li', { class: 'fam-row' },
          el('span', { class: 'fam-row-ico', 'aria-hidden': 'true' }, F.icon('phone')),
          el('div', { class: 'fam-row-main' },
            el('div', { class: 'fam-row-title' }, deviceTitle(d)),
            el('div', { class: 'fam-row-meta' }, nameOf(d.username) + ' · ' + F.t('family.overview.first_seen', { when: F.when(d.firstSeen) }))));
      }))
      : empty('phone', F.t('family.overview.no_new_devices'));

    var storage = members.length
      ? el('div', { class: 'fam-storage' }, members.map(function (m) {
        return meter(m.storageUsedBytes, m.storageLimitGb > 0 ? m.storageLimitGb * 1e9 : 0, m.displayName);
      }))
      : empty('folder', F.t('family.overview.storage_empty'));

    var address = session.publicUrl
      ? card(F.t('family.overview.address_card'), null, null,
        el('p', { class: 'fam-where-uses' }, F.icon('globe'), el('span', null, F.t('family.overview.links_anywhere'), ' ', el('code', null, session.publicUrl))),
        el('div', { class: 'fam-actions' }, el('a', { class: 'btn btn-sm btn-ghost', href: dashboardLink(OUTSIDE_ADDRESS) }, F.icon('out'), F.t('family.overview.address_change'))))
      : addressNotice(function () { route(); });

    F.clear(main);
    F.append(main, [
      pageHeader('pulse', F.t(VIEWS_INFO.overview[0]), F.t('family.overview.family_desc'),
        el('button', { class: 'btn btn-primary', type: 'button', onclick: addMemberSheet }, F.icon('plus'), F.t('family.overview.add_someone'))),
      next,
      el('div', { class: 'fam-grid two' },
        card(F.t('family.overview.playing_title'), streams.length ? F.plural('family.overview.streams', streams.length) : F.t('family.overview.by_member'), null, playing),
        card(F.t('family.overview.waiting_title'), waiting.length ? F.t('family.overview.waiting_asked') : F.t('family.overview.waiting_empty'), null, requestList)),
      el('div', { class: 'fam-grid two' },
        card(F.t('family.overview.new_devices_title'), F.t('family.overview.new_devices_desc'), null, newDevices),
        card(F.t('family.overview.storage_title'), F.t('family.overview.storage_desc'), null, storage)),
      address
    ]);
  }

  // Someone outside the family: the apps Octo has seen them use, and their audio quality.
  async function viewGuestOverview(main) {
    var reply = await api('GET', '/me/devices');
    var devices = reply.ok ? reply.data : [];
    F.clear(main);
    F.append(main, [
      pageHeader('pulse', F.t('family.overview.hi', { name: session.displayName }), F.t('family.guest.desc')),
      nextStep('sliders', F.t('family.guest.quality_title'), F.t('family.guest.quality_desc'), el('a', { class: 'btn', href: '#/quality' }, F.t('family.guest.quality_open'))),
      card(F.t('family.guest.devices_title'), F.plural('family.guest.apps_seen', devices.length), null,
        devices.length ? el('ul', { class: 'fam-list' }, devices.slice(0, 5).map(function (d) { return deviceRow(d, {}); }))
          : empty('phone', F.t('family.guest.no_device')))
    ]);
  }

  // ── You: Devices ─────────────────────────────────────────────────────────────────────
  function deviceTitle(device) {
    return device.name || device.app || F.t('family.devices.an_app');
  }

  // One device: its name, app, when it was last seen, where and what it plays. `options.quality`
  // adds the quality choice; `options.forget` (the route to DELETE it at) adds Remove from list.
  function deviceRow(device, options) {
    options = options || {};
    var playing = device.playing ? el('div', { class: 'fam-row-meta fam-playing' }, F.icon('radio'), el('span', null, F.t('family.devices.playing'), ' ', el('strong', null, device.playing.title), device.playing.artist ? ' ' + F.t('family.devices.by_artist', { artist: device.playing.artist }) : '')) : null;
    var side = el('div', { class: 'fam-row-side' });
    if (options.quality) {
      var select = el('select', { class: 'set-input fam-select', 'aria-label': F.t('family.devices.quality_for', { device: deviceTitle(device) }), onchange: async function () {
        var reply = await api('PUT', '/me/devices/' + encodeURIComponent(device.id), { quality: select.value });
        if (!reply.ok) return F.toast(F.errorOf(reply), true);
        F.toast(select.value === 'Account' ? F.t('family.devices.follows_quality') : F.t('family.devices.app_decides_toast'));
      } },
      el('option', { value: 'Account' }, F.t('family.devices.use_my_quality')),
      el('option', { value: 'App' }, F.t('family.devices.let_app_decide')));
      select.value = device.quality || 'Account';
      side.appendChild(select);
    }
    if (options.forget) {
      side.appendChild(el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: async function () {
        if (!confirmIn(F.t('family.devices.remove_confirm', { device: deviceTitle(device) }))) return;
        var reply = await api('DELETE', options.forget + encodeURIComponent(device.id));
        if (!reply.ok) return F.toast(F.errorOf(reply), true);
        F.toast(F.t('family.devices.removed'));
        if (options.after) options.after();
      } }, F.t('family.devices.remove')));
    }
    var web = /browser|navidrome/i.test(device.app || '') || /browser/i.test(device.name || '');
    return el('li', { class: 'fam-row stack' },
      el('span', { class: 'fam-row-ico', 'aria-hidden': 'true' }, F.icon(web ? 'globe' : 'phone')),
      el('div', { class: 'fam-row-main' },
        el('div', { class: 'fam-row-title' }, deviceTitle(device)),
        el('div', { class: 'fam-row-meta' },
          [options.owner ? device.username : null, device.name ? device.app : null, F.ago(device.lastSeen)].filter(Boolean).join(' · ')),
        el('div', { class: 'fam-badges' }, placeBadge(device.place), device.quality === 'App' ? badge(F.t('family.devices.app_decides')) : null),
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
      ? el('button', { class: 'btn', type: 'button', onclick: signOutEverywhere }, F.icon('signin'), F.t('family.devices.sign_out_everywhere'))
      : null;
    F.clear(main);
    F.append(main, [
      pageHeader('phone', F.t(VIEWS_INFO.devices[0]), session.managed
        ? F.t('family.devices.desc')
        : F.t('family.devices.desc_guest'), everywhere),
      card(null, null, null, devices.length ? list : empty('phone',
        session.managed ? F.t('family.devices.empty') : F.t('family.devices.empty_guest'),
        session.managed ? el('a', { class: 'btn btn-primary', href: '#/account' }, F.icon('key'), F.t('family.overview.your_login')) : null)),
      session.managed ? el('p', { class: 'fam-help fam-gap' }, F.t('family.devices.tidy_help')) : null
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
    var more = el('button', { class: 'btn', type: 'button', hidden: true }, F.t('family.library.show_more'));
    var summary = el('div');
    var body = el('div', { class: 'fam-gap' }, list);
    var load = async function () {
      var reply = await api('GET', '/me/library?offset=' + offset + '&size=' + size);
      if (!reply.ok) return failed(main, reply);
      var page = reply.data;
      F.clear(summary).appendChild(meter(page.usedBytes, page.limitBytes, F.plural('family.library.songs', page.total)));
      if (!page.total) {
        F.clear(body).appendChild(empty('folder', F.t('family.library.empty'),
          el('a', { class: 'btn', href: '#/saved' }, F.t('family.overview.open_saved'))));
      }
      page.songs.forEach(function (song) {
        var row = el('li', { class: 'fam-row stack' },
          cover(song.coverArt || song.id, song.title),
          el('div', { class: 'fam-row-main' },
            el('div', { class: 'fam-row-title' }, song.title),
            el('div', { class: 'fam-row-meta' }, [song.artist, song.album, F.bytes(song.size)].filter(Boolean).join(' · '))),
          el('div', { class: 'fam-row-side' }, el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: async function () {
            if (!confirmIn(F.t('family.library.remove_confirm', { title: song.title }))) return;
            var r = await api('DELETE', '/me/library/' + encodeURIComponent(song.id));
            if (!r.ok) return F.toast(F.errorOf(r), true);
            row.remove();
            F.toast(F.t('family.library.removed'));
          } }, F.t('family.library.remove'))));
        list.appendChild(row);
      });
      offset += page.songs.length;
      more.hidden = offset >= page.total;
    };
    more.addEventListener('click', load);
    F.clear(main);
    F.append(main, [
      pageHeader('folder', F.t(VIEWS_INFO.library[0]), F.t('family.library.desc')),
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
          mayAsk ? el('button', { class: 'btn btn-sm btn-primary', type: 'button', onclick: function () { askSheet(song); } }, F.t('family.ask.title')) : null,
          el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: async function () {
            var r = await api('DELETE', '/me/saved/' + encodeURIComponent(song.id));
            if (!r.ok) return F.toast(F.errorOf(r), true);
            row.remove();
            F.toast(F.t('family.saved.removed'));
          } }, F.t('family.library.remove'))));
      songs.appendChild(row);
    });
    saved.albums.forEach(function (album) {
      var row = el('li', { class: 'fam-row stack' },
        cover(album.coverArt, album.name),
        el('div', { class: 'fam-row-main' },
          el('div', { class: 'fam-row-title' }, album.name),
          el('div', { class: 'fam-row-meta' }, [F.t('family.saved.album'), album.artist, album.songCount ? F.plural('family.library.songs', album.songCount) : null].filter(Boolean).join(' · '))),
        el('div', { class: 'fam-row-side' }, el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: async function () {
          var r = await api('DELETE', '/me/saved/' + encodeURIComponent(album.id));
          if (!r.ok) return F.toast(F.errorOf(r), true);
          row.remove();
        } }, F.t('family.library.remove'))));
      songs.appendChild(row);
    });
    F.clear(main);
    F.append(main, [
      pageHeader('heart', F.t(VIEWS_INFO.saved[0]), hidden ? F.t('family.saved.desc_hidden') : mayAsk ? F.t('family.saved.desc_ask') : F.t('family.saved.desc')),
      card(null, null, null, hidden ? empty('heart', hidden) : saved.songs.length || saved.albums.length ? songs
        : empty('heart', F.t('family.saved.empty')))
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
    return F.t(web ? IMPORT_WORDS.card.sent : IMPORT_WORDS.card.sentNoWeb, { approver: (approval && approval.by) || F.t('family.import.owner_start') });
  }

  function importGuide(service) {
    var tile = String(service.tile || '').trim() || service.name;
    var steps = IMPORT_GUIDE.steps;
    return {
      title: F.t(IMPORT_GUIDE.title, { service: service.name }),
      line: F.t(IMPORT_GUIDE.line),
      steps: [F.t(steps[0], { tile: tile }), F.t(steps[1], { service: service.name }), F.t(steps[2]), F.t(steps[3])],
      back: F.t(IMPORT_GUIDE.back),
      open: F.t(IMPORT_GUIDE.open),
      notNow: F.t(IMPORT_GUIDE.notNow)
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
    if (list.total > 0 && onServer >= list.total) return F.t(c.all, { total: list.total });
    var parts = list.streamWithoutDownloading
      ? [F.t(c.streaming, { onServer: onServer }), web > 0 ? F.t(c.web, { web: web }) : null]
      : [F.t(c.notStreaming, { onServer: onServer, total: list.total || 0 }), list.missing > 0 ? F.t(c.notHere, { notHere: list.missing }) : null];
    parts.push(keeping > 0 ? F.t(c.keeping, { keeping: keeping }) : null);
    parts.push(!list.streamWithoutDownloading && list.notFound > 0 ? F.t(c.noCopy, { notFound: list.notFound }) : null);
    return parts.filter(Boolean).join(F.t(c.separator));
  }

  function keepState(data, me) {
    var t = data.totals;
    if (!t) return null;
    var w = IMPORT_WORDS.card;
    var trickle = data.trickle || {};
    var toKeep = t.keepable || 0;
    var saving = t.saving || 0;
    var kept = trickle.done || 0;
    var owner = String(me.ownerName || '').trim() || F.t('family.import.owner');
    var by = data.approval && data.approval.by;
    if (!toKeep && !saving) {
      var keeping = (data.lists || []).some(function (list) { return list.getMissing; });
      if (!keeping) return null;
      var onServer = Number(t.onServer) || 0;
      return { kind: 'done', line: t.noCopy > 0 ? F.t(w.done, { onServer: onServer, noCopy: t.noCopy }) : F.t(w.doneAll, { onServer: onServer }) };
    }
    if (me.outsideMusic === 'Off') return { kind: 'off', line: F.t(OUTSIDE_WORDS.Off.plan) };
    if (me.outsideMusic === 'StreamOnly') return cleanOnly(me) ? null : { kind: 'off', line: F.t(w.streamOnly) };
    if (me.abilities && me.abilities.addToLibrary === 'SaveOnly') return null;
    if (!(trickle.perHour > 0)) return { kind: 'off', line: F.t(cleanOnly(me) ? w.keepingOffNoWeb : w.keepingOff) + ' ' + F.t(w.keepingOffAsk, { owner: owner }) };
    if (saving) {
      var paused = trickle.state === 'paused';
      var left = t.etaHoursLeft != null && !paused ? F.t(IMPORT_WORDS.counts.separator) + F.t(w.progressEta, { eta: etaWords(t.etaHoursLeft) }) : '';
      var quiet = !trickle.state || trickle.state === 'running' || trickle.state === 'idle';
      return { kind: 'progress', line: F.t(w.progress, { saving: saving }) + left, status: quiet ? '' : trickle.label || '', done: kept, of: kept + saving, paused: paused };
    }
    if (t.destination === 'own' && t.spaceLimitBytes > 0 && t.spaceUsedBytes >= t.spaceLimitBytes) {
      return { kind: 'full', line: F.t(w.full, { used: F.bytes(t.spaceUsedBytes), limit: F.bytes(t.spaceLimitBytes), owner: owner }) };
    }
    if (data.approval && data.approval.needed) {
      if (data.approval.askedUtc) {
        var day = F.date(data.approval.askedUtc, { month: 'long', day: 'numeric' });
        return { kind: 'asked', line: F.t(w.asked, { approver: by || F.t('family.import.owner'), date: day }) };
      }
      return { kind: 'approval', line: F.t(w.approval, { approver: by || F.t('family.import.owner_start') }), ask: F.t(w.ask, { approver: by || F.t('family.import.owner') }) };
    }
    var where = t.destination === 'shared' ? F.t(w.shared)
      : t.spaceLimitBytes > 0 ? F.plural(w.own, Number(t.roomFor) || 0, { used: F.bytes(t.spaceUsedBytes), limit: F.bytes(t.spaceLimitBytes) })
        : F.t(w.ownNoLimit);
    var eta = t.etaHoursIfAll != null ? F.plural(w.eta, Number(trickle.perHour) || 0, { eta: etaWords(t.etaHoursIfAll) }) : '';
    return { kind: 'ready', line: [where, eta].filter(Boolean).join(' '), keepAll: F.plural(w.keepAll, toKeep) };
  }

  function keepCard(state, act) {
    var w = IMPORT_WORDS.card;
    var button = function (kind, words, look) {
      return el('button', { class: 'btn' + (look ? ' ' + look : ''), type: 'button', onclick: function () { act(kind, this); } }, words);
    };
    var buttons = state.kind === 'ready' ? [button('keep', state.keepAll, 'btn-primary'), button('pick', F.t(w.pickLists), 'btn-ghost')]
      : state.kind === 'approval' ? [button('keep', state.ask, 'btn-primary')]
        : state.kind === 'asked' ? [button('stop', F.t(w.stop), 'btn-ghost')]
          : state.kind === 'progress' ? [button(state.paused ? 'resume' : 'pause', F.t(state.paused ? w.resume : w.pause), ''), button('stop', F.t(w.stop), 'btn-ghost')]
            : [];
    var pct = state.of > 0 ? Math.round((state.done / state.of) * 100) : 0;
    var node = card(F.t(w.title), null, null,
      el('p', { class: 'imp-keep-line', role: 'status' }, state.line),
      state.status ? el('div', { class: 'fam-badges' }, badge(state.status, 'warn')) : null,
      state.kind === 'progress' ? el('div', { class: 'fam-bar', role: 'progressbar', 'aria-label': F.t(w.title), 'aria-valuemin': 0, 'aria-valuemax': 100, 'aria-valuenow': pct }, el('span', { style: 'width:' + pct + '%' })) : null,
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

    var grid = el('div', { class: 'imp-svc-grid', role: 'group', 'aria-label': F.t('family.import.where_title') });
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

    var pollTimer = null;
    function needsPoll() {
      var t = data.totals || {};
      var tr = data.trickle || {};
      return (t.saving || 0) > 0 || (tr.queued || 0) > 0 || (tr.downloading || 0) > 0;
    }
    function schedulePoll() {
      if (pollTimer) { clearTimeout(pollTimer); pollTimer = null; }
      if (!needsPoll() || !main.isConnected) return;
      pollTimer = setTimeout(async function () {
        pollTimer = null;
        if (!main.isConnected) return;
        await reload();
      }, 3000);
    }

    async function reload() {
      var again = await api('GET', '/me/imports');
      if (!again.ok) return;
      data = again.data;
      drawKeep();
      drawLists(data.lists || []);
      schedulePoll();
    }

    async function added(answer) {
      F.toast(answer.message || F.t('family.import.list_in'));
      await reload();
    }

    var file = el('input', { class: 'set-input', type: 'file', id: 'fam-imp-file', accept: '.csv,.txt,.json,.zip,text/csv,text/plain,application/json,application/zip' });
    var upload = el('button', { class: 'btn btn-primary btn-block fam-big', type: 'button', onclick: async function () {
      var chosen = file.files && file.files[0];
      if (!chosen) return F.toast(F.t('family.import.choose_file'), true);
      var form = new FormData();
      form.append('file', chosen, chosen.name);
      upload.disabled = true;
      upload.textContent = F.t('family.import.reading');
      var res = null;
      var answer = {};
      try {
        res = await window.OctoI18n.fetch('/api/family/me/imports/file', { method: 'POST', credentials: 'same-origin', headers: { 'X-Octo-Family': '1' }, body: form });
        answer = await res.json().catch(function () { return {}; });
      } catch (e) {
        answer = { error: F.t('family.common.no_answer') };
      }
      upload.disabled = false;
      upload.textContent = F.t('family.import.upload');
      if (!res || !res.ok) return F.toast(answer.message || answer.error || F.t('family.import.unreadable'), true);
      file.value = '';
      added(answer);
    } }, F.t('family.import.upload'));

    var name = el('input', { class: 'set-input', type: 'text', id: 'fam-imp-name', autocomplete: 'off', placeholder: F.t('family.import.pasted_list') });
    var text = el('textarea', { class: 'set-input imp-paste-box', id: 'fam-imp-text', rows: '6', spellcheck: 'false', placeholder: F.t('family.import.paste_example') });
    var paste = el('button', { class: 'btn btn-block fam-big', type: 'button', onclick: async function () {
      if (!text.value.trim()) return F.toast(F.t('family.import.paste_first'), true);
      paste.disabled = true;
      var r = await api('POST', '/me/imports/text', { name: name.value.trim(), text: text.value });
      paste.disabled = false;
      if (!r.ok) return F.toast((r.data && r.data.message) || F.errorOf(r), true);
      text.value = '';
      name.value = '';
      added(r.data);
    } }, F.t('family.import.add_list'));

    var lists = el('ul', { class: 'fam-list' });
    var listsCard = card(F.t('family.import.lists_title'), F.t('family.import.lists_desc'), null, lists);

    function mayKeep() {
      return me.outsideMusic !== 'Off' && me.outsideMusic !== 'StreamOnly' && !(me.abilities && me.abilities.addToLibrary === 'SaveOnly') && !!(data.trickle && data.trickle.perHour > 0);
    }

    function listSwitch(list, action, words, on) {
      var sw = switchControl(!!on, F.t('family.import.switch_for', { words: words, list: list.name }), async function () {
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
      if (action === 'get-missing') sw.input.setAttribute('data-imp-keep', '');
      return el('span', { class: 'fam-inline-switch' }, el('span', { class: 'fam-row-meta' }, words), sw.node);
    }

    function listSwitches(list) {
      if (!data.totals || list.gone || !list.matchedUtc) return null;
      var side = el('div', { class: 'fam-row-side imp-list-switches' });
      if (me.outsideMusic !== 'Off' && !cleanOnly(me)) side.appendChild(listSwitch(list, 'stream', F.t(IMPORT_WORDS.switches.stream), list.streamWithoutDownloading));
      if (mayKeep()) side.appendChild(listSwitch(list, 'get-missing', F.t(IMPORT_WORDS.switches.keep), list.getMissing));
      return side.childNodes.length ? side : null;
    }

    function drawLists(rows) {
      F.clear(lists);
      if (!rows.length) {
        lists.appendChild(el('li', { class: 'fam-quiet' }, F.t('family.import.no_lists')));
        return;
      }
      rows.forEach(function (list) {
        lists.appendChild(el('li', { class: 'fam-row stack' },
          el('span', { class: 'fam-row-ico', 'aria-hidden': 'true' }, F.icon('playlist')),
          el('div', { class: 'fam-row-main' },
            el('div', { class: 'fam-row-title' }, list.name),
            el('div', { class: 'fam-row-meta' }, countsLine((cleanOnly(me) || me.outsideMusic === 'Off') ? Object.assign({}, list, { streamWithoutDownloading: false }) : list))),
          listSwitches(list)));
      });
    }

    async function keepAct(kind, button) {
      if (kind === 'pick') {
        var first = lists.querySelector('.imp-list-switches input[data-imp-keep]');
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
      pageHeader('playlist', F.t(VIEWS_INFO.import[0]), F.t('family.import.desc')),
      data.libraryProblem ? el('p', { class: 'notice notice-warn' }, data.libraryProblem) : null,
      notice,
      cleanOnly(me) && me.outsideMusic !== 'Off' ? el('p', { class: 'notice', role: 'status' }, F.t(IMPORT_WORDS.notes.kid)) : null,
      keepSlot,
      card(F.t('family.import.where_title'), F.t('family.import.where_desc'), null, grid),
      card(F.t('family.import.upload'), F.t('family.import.upload_desc'), null,
        el('div', { class: 'fam-form' }, el('label', { class: 'fam-label', for: 'fam-imp-file' }, F.t('family.import.file'), file), upload)),
      card(F.t('family.import.paste_title'), F.t('family.import.paste_desc'), null,
        el('div', { class: 'fam-form' },
          el('label', { class: 'fam-label', for: 'fam-imp-name' }, F.t('family.import.name'), name),
          el('label', { class: 'fam-label', for: 'fam-imp-text' }, F.t('family.import.songs'), text),
          paste)),
      listsCard
    ]);
    schedulePoll();
  }

  function askSheet(song) {
    var max = (session.abilities && session.abilities.requestQuality) || 'Best';
    var rank = { Mp3: 0, Flac: 1, Best: 2 };
    var options = [['Best', F.t('family.ask.best')], ['Flac', 'FLAC'], ['Mp3', 'MP3']].filter(function (o) { return rank[o[0]] <= rank[max]; });
    var quality = options[0][0];
    var send = el('button', { class: 'btn btn-primary', type: 'button', onclick: async function () {
      var reply = await api('POST', '/me/requests', { id: song.id, quality: quality });
      if (!reply.ok) return F.toast(F.errorOf(reply), true);
      F.closeSheet();
      F.toast(reply.data.state === 'Done' ? F.t('family.ask.in_library') : reply.data.state === 'Approved' ? F.t('family.ask.approved') : F.t('family.ask.asked'));
    } }, F.t('family.ask.title'));
    F.openSheet(F.t('family.ask.title'), el('div', { class: 'fam-form' },
      el('div', { class: 'fam-label' }, F.t('family.ask.quality'), segmented(options, quality, function (v) { quality = v; }, F.t('family.ask.quality')))),
    { sub: song.artist ? F.t('family.ask.sub_by', { title: song.title, artist: song.artist }) : song.title, foot: [el('span'), send] });
  }

  function requestRow(request, options) {
    options = options || {};
    var isFix = request.kind === 'Fix';
    var fixLabel = isFix ? fixIssueLabel(request.fix) : '';
    var side = el('div', { class: 'fam-row-side' });
    var asker = request.displayName || request.username;
    var note = el('input', { class: 'set-input', placeholder: F.t('family.requests.note_placeholder'), 'aria-label': asker ? F.t('family.requests.note_for', { name: asker }) : F.t('family.requests.note_for_them') });
    if (options.decide && request.state === 'Pending') {
      side.appendChild(el('button', { class: 'btn btn-sm btn-primary', type: 'button', onclick: function () { options.decide(request, true, note.value); } }, F.t('family.requests.approve')));
      side.appendChild(el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: function () { options.decide(request, false, note.value); } }, F.t('family.requests.decline')));
    }
    if (options.cancel && request.state === 'Pending') {
      side.appendChild(el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: function () { options.cancel(request); } }, F.t('family.requests.cancel')));
    }
    if (options.retry && !isFix && request.state === 'Failed' && request.quality === 'Flac') {
      side.appendChild(el('button', { class: 'btn btn-sm', type: 'button', onclick: function () { options.retry(request); } }, F.t('family.requests.try_mp3')));
    }
    var meta = [request.artist, request.album].filter(Boolean).join(' · ');
    var who = options.decide ? F.t('family.requests.asked_by', { name: request.displayName, when: F.when(request.created) }) : F.t('family.requests.asked', { when: F.when(request.created) });
    var warning = !isFix && options.fullFor && options.fullFor(request) ? el('div', { class: 'fam-row-meta fam-warn-text' }, options.fullFor(request)) : null;
    var badges = isFix
      ? el('div', { class: 'fam-badges' }, stateBadge(request.state), badge(F.t('family.requests.song_fix'), 'accent'), fixLabel ? badge(fixLabel) : null)
      : el('div', { class: 'fam-badges' }, stateBadge(request.state), badge(qualityWord(request.quality)));
    return el('li', { class: 'fam-row stack' },
      cover(request.coverArt, requestTitle(request)),
      el('div', { class: 'fam-row-main' },
        el('div', { class: 'fam-row-title' }, requestTitle(request) || request.target),
        meta ? el('div', { class: 'fam-row-meta' }, meta) : null,
        el('div', { class: 'fam-row-meta' }, who),
        badges,
        request.note ? el('div', { class: 'fam-row-meta' }, F.t('family.requests.note', { note: request.note })) : null,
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
        if (!confirmIn(requestTitle(r) ? F.t('family.requests.cancel_confirm', { title: requestTitle(r) }) : F.t('family.requests.cancel_confirm_song'))) return;
        var answer = await api('DELETE', '/me/requests/' + encodeURIComponent(r.id));
        if (!answer.ok) return F.toast(F.errorOf(answer), true);
        F.toast(F.t('family.requests.canceled'));
        viewRequests(main);
      }, retry: async function (r) {
        var answer = await api('POST', '/me/requests', { id: r.target, quality: 'Mp3' });
        if (!answer.ok) return F.toast(F.errorOf(answer), true);
        F.toast(answer.data.state === 'Pending' ? F.t('family.requests.mp3_wait') : F.t('family.requests.mp3_asked'));
        viewRequests(main);
      } }));
    });
    F.clear(main);
    F.append(main, [
      pageHeader('tray', F.t(VIEWS_INFO.requests[0]), F.t('family.requests.desc')),
      card(null, null, null, reply.data.length ? list
        : empty('tray', F.t('family.requests.empty'), el('a', { class: 'btn', href: '#/saved' }, F.t('family.overview.open_saved'))))
    ]);
  }

  // ── You: Ready to play ───────────────────────────────────────────────────────────────
  var KEEP_READY_KINDS = { import: 'family.ready.kind_import', mix: 'family.ready.kind_mix', chart: 'family.ready.kind_chart', family: 'family.ready.kind_family' };

  function keepReadyMeta(list) {
    var parts = [F.t(KEEP_READY_KINDS[list.kind] || 'family.ready.kind_playlist')];
    if (!list.outside) {
      parts.push(F.t('family.ready.all_in_library'));
    } else {
      parts.push(F.t('family.ready.ready_of', { ready: list.previewsReady, outside: list.outside }));
      if (list.flacReady) parts.push(F.t('family.ready.as_flac', { flac: list.flacReady }));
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
      var most = switchControl(view.mostPlayed, F.t('family.ready.most'), function () {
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
        list.byMostPlayed ? el('span', { class: 'kr-tag' }, F.t('family.ready.played_most')) : null);
      });
      var note = '';
      if (!view.enabled) note = F.t('family.ready.off');
      else if (!view.lists.length) note = F.t('family.ready.none');
      else if (view.mostPlayed && !view.listeningOn) note = F.t('family.ready.needs_listening');
      // The row that had the focus keeps it through the redraw.
      var focused = document.activeElement && document.activeElement.closest && document.activeElement.closest('.kr-list');
      var focusedId = focused ? focused.getAttribute('data-id') : null;
      F.clear(main);
      F.append(main, [
        pageHeader('stack', F.t('family.nav.ready'), F.t('family.ready.desc')),
        rowsCard([
          setRow(F.t('family.ready.most'), F.t('family.ready.most_desc'), most.node),
          rows.length ? el('div', { class: 'kr-lists', role: 'group', 'aria-label': F.t('family.ready.lists_label') }, rows) : null,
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
    var qualityName = function (value) {
      var row = QUALITIES.filter(function (option) { return option[0] === value; })[0];
      return row ? F.t(row[1]) : value;
    };
    var helpOf = function (value) {
      return QUALITY_HELP[value] ? F.t(QUALITY_HELP[value]) : '';
    };
    var save = async function (place, value) {
      var body = {};
      body[place] = value;
      var r = await api('PUT', '/me/quality', body);
      if (!r.ok) return F.toast(F.errorOf(r), true);
      q = r.data;
      F.toast(F.t(place === 'home' ? 'family.audio.toast_home' : 'family.audio.toast_away', { quality: qualityName(value) }));
      describe();
    };
    var describe = function () {
      var lines = [F.t('family.audio.help_line', { home: helpOf(q.home), away: helpOf(q.away) })];
      if (q.familyLimitKbps > 0) lines.push(F.t('family.audio.limit', { kbps: q.familyLimitKbps }));
      if (q.familyAwayLimitKbps > 0) lines.push(F.t('family.audio.limit_away', { kbps: q.familyAwayLimitKbps }));
      help.textContent = lines.join(' ');
    };
    describe();
    F.clear(main);
    F.append(main, [
      pageHeader('sliders', F.t('family.nav.quality'), F.t('family.audio.desc')),
      rowsCard([
        setRow(F.t('family.audio.home'), F.t('family.audio.home_desc'), segmented(QUALITIES.map(function (option) { return [option[0], F.t(option[1])]; }), q.home, function (v) { save('home', v); }, F.t('family.audio.home_label'))),
        setRow(F.t('family.audio.away'), F.t('family.audio.away_desc'), segmented(QUALITIES.map(function (option) { return [option[0], F.t(option[1])]; }), q.away, function (v) { save('away', v); }, F.t('family.audio.away_label'))),
        el('div', { class: 'set-row' }, help)
      ]),
      el('p', { class: 'fam-help fam-gap' }, F.t('family.audio.outside_note'))
    ]);
  }

  async function viewAccount(main) {
    var replies = await Promise.all([api('GET', '/me'), api('GET', '/me/login')]);
    if (!replies[0].ok) return failed(main, replies[0]);
    var password = passwordCard();
    var getOcto = getOctoCard();
    F.clear(main);
    F.append(main, [
      pageHeader('key', F.t('family.nav.account'), F.t('family.account.desc')),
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
    return card(F.t('family.account.login'), F.t('family.account.login_desc'), null,
      F.loginCard(login, { changePassword: onChange || function () { location.hash = '#/account?password'; } }));
  }

  // Signing in on a new device by QR code starts from an app that is already signed in.
  function handOverCard() {
    return card(F.t('family.account.handover'), null, null,
      el('p', { class: 'fam-where-uses' }, F.icon('qr'),
        el('span', null, F.around('family.account.handover_steps', 'action', el('strong', null, F.t('family.account.handover_action'))))),
      el('p', { class: 'fam-help' }, F.t('family.account.handover_note')));
  }

  function getOctoCard() {
    return card(F.t('family.account.get_octo'), F.t('family.account.get_octo_desc'), null,
      window.OctoApps ? el('div', { class: 'fam-gap' }, F.getOcto()) : null);
  }

  function leaveCard(me) {
    return card(F.t('family.leave.title'), F.t('family.leave.desc'), null,
      el('div', { class: 'fam-actions' },
        el('button', { class: 'btn btn-ghost btn-danger', type: 'button', onclick: function () { leaveSheet(me); } }, F.t('family.leave.title'))));
  }

  function leaveSheet(me) {
    var owner = String(me.ownerName || '').trim();
    var confirmInput = el('input', { class: 'set-input', id: 'confirm-leave', autocapitalize: 'none', spellcheck: 'false', autocomplete: 'off' });
    var error = el('p', { class: 'field-error', role: 'alert' });
    var cancel = el('button', { class: 'btn btn-ghost', type: 'button', onclick: F.closeSheet }, F.t('family.leave.cancel'));
    var button = el('button', { class: 'btn btn-primary btn-destructive', type: 'submit', form: 'leave-family', disabled: true }, F.t('family.leave.title'));
    var matches = function () { return confirmInput.value.trim().toLowerCase() === String(me.username).toLowerCase(); };
    confirmInput.addEventListener('input', function () {
      error.textContent = '';
      button.textContent = F.t('family.leave.title');
      button.disabled = !matches();
    });
    var form = el('form', { class: 'fam-form', id: 'leave-family', onsubmit: async function (e) {
      e.preventDefault();
      if (!matches()) return;
      error.textContent = '';
      button.disabled = true;
      cancel.disabled = true;
      confirmInput.disabled = true;
      if (F.setSheetBusy) F.setSheetBusy(true);
      var r = await api('POST', '/me/leave', { confirm: confirmInput.value.trim() });
      if (F.setSheetBusy) F.setSheetBusy(false);
      cancel.disabled = false;
      confirmInput.disabled = false;
      if (r.status === 204 || r.status === 202 || r.status === 401 || (r.data && r.data.code === 'not_member')) {
        F.closeSheet();
        session = null;
        location.hash = '';
        renderSignIn(F.t('family.leave.left', { host: location.host }));
        return;
      }
      button.disabled = !matches();
      var serverDown = r.status >= 500;
      var refused = serverDown ? F.t('family.leave.unfinished') : F.errorOf(r);
      if (!stillOpen(sheet, form)) return F.toast(refused, true);
      error.textContent = refused;
      if (serverDown) button.textContent = F.t('family.leave.try_again');
    } },
    el('ul', { class: 'fam-lines' },
      el('li', null, F.t('family.leave.desc')),
      el('li', null, F.t('family.leave.line_deleted')),
      el('li', null, F.t('family.leave.line_copies')),
      el('li', null, owner ? F.t('family.leave.stay_with', { owner: owner }) : F.t('family.leave.stay_with_owner')),
      el('li', null, F.t('family.leave.line_again'))),
    el('label', { class: 'fam-label', for: 'confirm-leave' }, F.t('family.leave.type_to_confirm', { username: me.username }), confirmInput),
    error);
    var sheet = F.openSheet(F.t('family.leave.sheet_title'), form, { foot: [cancel, button] });
    confirmInput.focus();
  }

  function randomTopic() {
    var letters = 'abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789';
    var bytes = new Uint8Array(24);
    crypto.getRandomValues(bytes);
    return Array.prototype.map.call(bytes, function (b) { return letters.charAt(b % letters.length); }).join('');
  }

  function ntfyCard(me) {
    var input = el('input', { class: 'set-input fam-mono', value: me.ntfyTopic || '', placeholder: F.t('family.ntfy.placeholder'), autocomplete: 'off', spellcheck: 'false', 'aria-label': F.t('family.ntfy.label') });
    var save = async function () {
      var reply = await api('PUT', '/me/ntfy', { topic: input.value.trim() });
      if (!reply.ok) return F.toast(F.errorOf(reply), true);
      F.toast(input.value.trim() ? F.t('family.ntfy.on') : F.t('family.ntfy.off'));
    };
    return card(F.t('family.ntfy.title'), F.t('family.ntfy.desc'), null,
      el('div', { class: 'fam-form' },
        el('div', { class: 'set-inline' }, input),
        el('div', { class: 'fam-actions' },
          el('button', { class: 'btn btn-ghost', type: 'button', onclick: function () { input.value = randomTopic(); } }, F.t('family.ntfy.suggest')),
          el('button', { class: 'btn btn-primary', type: 'button', onclick: save }, F.t('family.ntfy.save'))),
        el('p', { class: 'fam-help' }, F.t('family.ntfy.help'))));
  }

  function lastFmCard() {
    var body = el('div', { class: 'fam-form' }, el('p', { class: 'fam-quiet' }, F.t('family.account.loading')));
    var node = card('Last.fm', F.t('family.lastfm.desc'), null, body);
    var load = async function () {
      var reply = await api('GET', '/me/lastfm');
      F.clear(body);
      if (!reply.ok) return body.appendChild(el('p', { class: 'field-error' }, F.errorOf(reply)));
      var info = reply.data;
      if (!info.available) {
        return body.appendChild(el('p', { class: 'fam-quiet' }, F.t('family.lastfm.unavailable')));
      }
      var user = info.user;
      if (user && user.connected) {
        body.appendChild(el('p', null, F.around('family.lastfm.connected_as', 'account', el('strong', null, user.lastFmUser || F.t('family.lastfm.your_account')))));
        body.appendChild(el('div', null, el('button', { class: 'btn btn-ghost', type: 'button', onclick: async function () {
          if (!confirmIn(F.t('family.lastfm.disconnect_confirm'))) return;
          var r = await api('POST', '/me/lastfm/disconnect', {});
          if (!r.ok) return F.toast(F.errorOf(r), true);
          F.toast(F.t('family.account.disconnected'));
          load();
        } }, F.t('family.account.disconnect'))));
        return;
      }
      body.appendChild(el('ol', { class: 'fam-steps' },
        el('li', null, F.t('family.lastfm.step_connect')),
        el('li', null, F.t('family.lastfm.step_finish'))));
      body.appendChild(el('div', { class: 'fam-actions' },
        el('button', { class: 'btn btn-primary', type: 'button', onclick: async function () {
          var r = await api('POST', '/me/lastfm/connect', {});
          if (!r.ok) return F.toast(F.errorOf(r), true);
          window.open(r.data.url, '_blank', 'noopener');
        } }, F.t('family.lastfm.connect')),
        el('button', { class: 'btn btn-ghost', type: 'button', onclick: async function () {
          var r = await api('POST', '/me/lastfm/finish', {});
          if (!r.ok) return F.toast(r.status === 409 ? F.t('family.lastfm.not_yet') : F.errorOf(r), true);
          F.toast(F.t('family.account.connected'));
          load();
        } }, F.t('family.lastfm.finish'))));
    };
    load();
    return node;
  }

  function listenBrainzCard() {
    var body = el('div', { class: 'fam-form' }, el('p', { class: 'fam-quiet' }, F.t('family.account.loading')));
    var node = card('ListenBrainz', F.t('family.listenbrainz.desc'), null, body);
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
        body.appendChild(el('p', null, F.t('family.listenbrainz.saved', { server: linkedTo })));
      }
      if (!info.enabled) {
        body.appendChild(el('p', { class: 'fam-quiet' }, F.t('family.listenbrainz.off')));
      } else if (info.libraryPlays === false) {
        body.appendChild(el('p', { class: 'fam-quiet' }, F.t('family.listenbrainz.outside_only')));
      }
      var input = el('input', {
        class: 'set-input fam-mono',
        type: 'password',
        autocomplete: 'new-password',
        spellcheck: 'false',
        'aria-label': F.t('family.listenbrainz.token_label')
      });
      var help = el('p', { class: 'fam-help' });
      var pick = el('select', { class: 'set-input', 'aria-label': F.t('family.listenbrainz.where_label'), onchange: describe },
        servers.map(function (name) { return el('option', { value: name }, name); }));
      if (servers.length) pick.value = linkedTo;
      var picked = function () { return servers.length ? pick.value : 'ListenBrainz'; };
      function describe() {
        var own = picked() !== 'ListenBrainz';
        input.setAttribute('aria-label', own ? F.t('family.listenbrainz.key_label', { server: picked() }) : F.t('family.listenbrainz.token_label'));
        input.placeholder = info.configured && picked() === linkedTo ? F.t('family.listenbrainz.replace_placeholder') : (own ? F.t('family.listenbrainz.key_placeholder') : F.t('family.listenbrainz.token_placeholder'));
        help.textContent = own ? F.t('family.listenbrainz.help_key', { server: picked() }) : F.t('family.listenbrainz.help_token');
      }
      describe();
      var status = el('p', { class: 'inline-note', role: 'status', hidden: true });
      var saveBtn = el('button', { class: 'btn btn-primary', type: 'button', onclick: async function () {
        var token = input.value.trim();
        if (!token) {
          status.hidden = false;
          status.className = 'inline-note error';
          status.textContent = picked() === 'ListenBrainz' ? F.t('family.listenbrainz.paste_token') : F.t('family.listenbrainz.paste_key', { server: picked() });
          input.focus();
          return;
        }
        saveBtn.disabled = true;
        status.hidden = false;
        status.className = 'inline-note busy';
        status.textContent = F.t('family.listenbrainz.checking_saving');
        var r = await api('PUT', '/me/listenbrainz', servers.length ? { token: token, server: picked() } : { token: token });
        saveBtn.disabled = false;
        if (!r.ok) {
          status.className = 'inline-note error';
          status.textContent = F.errorOf(r);
          return;
        }
        F.toast(r.data.detail || F.t('family.listenbrainz.token_saved'));
        load();
      } }, info.configured ? F.t('family.listenbrainz.replace') : F.t('family.listenbrainz.save'));
      var actions = el('div', { class: 'fam-actions' }, saveBtn);
      if (info.configured) {
        var checkBtn = el('button', { class: 'btn btn-ghost', type: 'button', onclick: async function () {
          checkBtn.disabled = true;
          status.hidden = false;
          status.className = 'inline-note busy';
          status.textContent = F.t('family.listenbrainz.checking');
          var r = await api('POST', '/me/listenbrainz/validate', {});
          checkBtn.disabled = false;
          if (!r.ok) {
            status.className = 'inline-note error';
            status.textContent = F.errorOf(r);
            return;
          }
          status.className = 'inline-note ' + (r.data.valid ? 'ok' : 'error');
          status.textContent = r.data.detail || (r.data.valid ? F.t('family.listenbrainz.valid') : F.t('family.listenbrainz.rejected', { server: linkedTo }));
          if (r.data.valid && info.trouble) load();
        } }, F.t('family.listenbrainz.check'));
        var disconnectBtn = el('button', { class: 'btn btn-ghost', type: 'button', onclick: async function () {
          if (!confirmIn(F.t('family.listenbrainz.disconnect_confirm', { server: linkedTo }))) return;
          var r = await api('DELETE', '/me/listenbrainz', {});
          if (!r.ok) return F.toast(F.errorOf(r), true);
          F.toast(F.t('family.account.disconnected'));
          load();
        } }, F.t('family.account.disconnect'));
        actions.appendChild(checkBtn);
        actions.appendChild(disconnectBtn);
      }
      if (servers.length) body.appendChild(el('label', { class: 'fam-label' }, F.t('family.listenbrainz.goes_to'), pick));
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
      if (!confirmIn(F.t('family.password_card.confirm'))) return;
      var reply = await api('PUT', '/me/password', { current: current.value, next: next.value });
      if (!reply.ok) { error.textContent = F.errorOf(reply); return; }
      current.value = '';
      next.value = '';
      F.toast(F.t('family.password_card.changed'));
    } },
    el('div', { class: 'set-grid2' },
      el('label', { class: 'fam-label', for: 'pw-current' }, F.t('family.password_card.current'), current),
      el('label', { class: 'fam-label', for: 'pw-next' }, F.t('family.password_card.next'), next, F.strengthHint(next))),
    error,
    el('div', null, el('button', { class: 'btn btn-primary', type: 'submit' }, F.t('family.login.change_password'))));
    return card(F.t('family.login.password'), F.t('family.password_card.desc'), null, form);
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
      placeholder: 'https://music.example.com', 'aria-label': F.t('family.address.label'), value: session.publicUrl || session.suggestedPublicUrl || '' });
    var result = el('p', { class: 'inline-note', role: 'status', hidden: true });
    var save = el('button', { class: 'btn btn-primary', type: 'submit' }, F.t('family.address.save'));
    var form = el('form', { class: 'fam-address', onsubmit: async function (e) {
      e.preventDefault();
      save.disabled = true;
      result.hidden = false;
      result.className = 'inline-note busy';
      result.textContent = F.t('family.address.saving');
      var r = await api('PUT', '/public-address', { url: input.value.trim() });
      if (!r.ok) {
        save.disabled = false;
        result.className = 'inline-note error';
        result.textContent = F.errorOf(r);
        return;
      }
      session.publicUrl = r.data.publicUrl;
      var words = F.t('family.address.saved');
      if (r.data.publicUrl) {
        result.textContent = F.t('family.address.checking');
        var check = await api('POST', '/public-address/check', {});
        words = check.ok ? F.t('family.address.saved_message', { message: check.data.message }) : F.t('family.address.saved');
        result.className = 'inline-note ' + (check.ok && check.data.reachable ? 'ok' : 'info');
      } else {
        result.className = 'inline-note ok';
      }
      result.textContent = words;
      save.disabled = false;
      if (onSaved) onSaved(r.data.publicUrl, words);
    } },
    el('div', { class: 'set-inline' }, input, save),
    session.suggestedPublicUrl && !session.publicUrl ? el('p', { class: 'fam-help' }, F.around('family.address.proxy_saw', 'url', el('code', null, session.suggestedPublicUrl))) : null,
    result);
    return form;
  }

  // The notice when links only work at home: what it means, the dashboard's control, and the
  // inline field for the owner.
  function addressNotice(onSaved) {
    return el('section', { class: 'notice notice-warn fam-address-notice' },
      el('p', null, el('strong', null, F.t('family.address.notice_title')), ' ', F.t('family.address.notice_text')),
      session.owner
        ? el('div', { class: 'fam-stack' },
          el('div', null, el('a', { class: 'btn btn-sm', href: dashboardLink(OUTSIDE_ADDRESS) }, F.icon('out'), F.t('family.address.set_on_server'))),
          el('p', { class: 'fam-help' }, F.t('family.address.type_here')),
          addressField(onSaved))
        : el('p', { class: 'fam-help' }, F.t('family.address.ask')));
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
    var parts = [pageHeader('users', F.t('family.nav.members'), F.t('family.members.desc'), addButton(F.t('family.members.add')))];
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
      } }, F.t('family.members.mark_now'));
      parts.push(el('div', { class: 'notice fam-notice-row' },
        el('div', null,
          el('strong', null, F.plural('family.members.unmarked', unrated.count), ' '),
          F.t('family.members.unmarked_text')),
        mark));
    }
    var grid = null;
    if (!members.length) {
      parts.push(card(null, null, null, empty('users', F.t('family.members.empty'),
        addButton(F.t('family.members.add')))));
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
    var parts = [pageHeader('users', F.t('family.members.off_title'), F.t('family.members.off_desc'))];
    if (session.role === 'Owner') {
      var report = el('div');
      var button = el('button', { class: 'btn btn-primary', type: 'button', onclick: async function () {
        button.disabled = true;
        var r = await api('POST', '/enable', { enabled: true });
        button.disabled = false;
        if (!r.ok) { F.clear(report).appendChild(el('p', { class: 'notice notice-error' }, F.errorOf(r))); return; }
        F.toast(F.t('family.members.on'));
        start();
      } }, F.t('family.members.turn_on'));
      parts.push(card(F.t('family.members.turn_on_title'), null, null,
        el('p', null, F.around(session.serverMode === 'octo' ? 'family.members.folder_octo' : 'family.members.folder_navidrome', 'path', el('code', null, session.membersPath))),
        el('div', { class: 'fam-actions' }, button),
        report));
    } else {
      parts.push(card(null, null, null, el('p', null, F.t('family.members.ask_on'))));
    }
    F.clear(main);
    F.append(main, parts);
  }

  function mayRemove(m) {
    return String(m.username).toLowerCase() !== String(session.username).toLowerCase() && (session.role === 'Owner' || m.role !== 'CoAdmin');
  }

  function memberCard(m, devices) {
    var limit = m.storageLimitGb > 0 ? m.storageLimitGb * 1e9 : 0;
    var badges = [badge(ROLE_WORDS[m.role] ? F.t(ROLE_WORDS[m.role]) : m.role, 'accent')];
    if (m.musicGoesTo === 'Shared') badges.push(badge(F.t('family.member.shared'), ''));
    if (m.suspended) badges.push(badge(F.t('family.member.paused'), 'bad'));
    if (!m.joined) badges.push(badge(F.t('family.member.not_joined'), 'warn'));
    if (m.needsPassword) badges.push(badge(F.t('family.member.needs_password'), 'warn'));
    if (m.playingNow) badges.push(badge(F.t('family.member.playing'), 'good'));
    if (m.pendingRequests) badges.push(badge(F.plural('family.member.requests_waiting', m.pendingRequests), 'warn'));
    if (m.removing) badges.push(badge(F.t('family.member.removing'), 'warn'));
    var more = el('details', { class: 'fam-more' },
      el('summary', { class: 'btn btn-sm btn-ghost', 'aria-label': F.t('family.member.more_for', { name: m.displayName }) }, F.t('family.member.more'), F.icon('caretDown')),
      el('div', { class: 'fam-more-menu' },
        el('button', { type: 'button', onclick: function () { suspend(m); } }, m.suspended ? F.t('family.member.resume') : F.t('family.member.pause')),
        el('button', { type: 'button', onclick: function () { repair(m); } }, F.t('family.member.repair')),
        mayRemove(m) ? el('button', { type: 'button', class: 'fam-danger', onclick: function () { removeSheet(m); } }, F.t('family.member.remove')) : null));
    return el('section', { class: 'info-card fam-card fam-member' },
      el('div', { class: 'fam-member-head' },
        F.avatar(m.displayName, 'fam-avatar-lg'),
        el('div', { class: 'fam-row-main' },
          el('h2', { class: 'fam-member-name' }, m.displayName),
          el('div', { class: 'fam-row-meta' }, m.username + ' · ' + F.plural('family.member.devices', m.devices)),
          el('div', { class: 'fam-badges' }, badges))),
      meter(m.storageUsedBytes, limit, F.t('family.member.library')),
      m.removeProblem && !m.removing ? el('div', { class: 'fam-actions' },
        el('span', { class: 'fam-row-meta fam-bad-text' }, F.t('family.member.remove_stopped', { problem: m.removeProblem })),
        el('button', { class: 'btn btn-sm', type: 'button', onclick: function () { removeSheet(m); } }, F.t('family.member.try_again'))) : null,
      m.removing ? null : el('div', { class: 'fam-actions' },
        el('button', { class: 'btn btn-sm btn-primary', type: 'button', onclick: function () { editMemberSheet(m); } }, F.t('family.member.edit')),
        el('button', { class: 'btn btn-sm', type: 'button', onclick: function () { memberDevicesSheet(m, devices); } }, F.t('family.member.devices_button')),
        m.joined
          ? el('button', { class: 'btn btn-sm', type: 'button', onclick: function () { resetPassword(m); } }, F.t('family.member.reset_password'))
          : el('button', { class: 'btn btn-sm', type: 'button', onclick: function () { inviteDialog(m, null); } }, F.t('family.member.send_link')),
        more));
  }

  function refreshFamily() {
    if (currentView() === 'members') route();
  }

  async function suspend(m) {
    if (!m.suspended && !confirmIn(F.t('family.member.pause_confirm', { name: m.displayName }))) return;
    var r = await api('PUT', '/members/' + encodeURIComponent(m.username), { suspended: !m.suspended });
    if (!r.ok) return F.toast(F.errorOf(r), true);
    F.toast(F.t(r.data.suspended ? 'family.member.paused_toast' : 'family.member.resumed_toast', { name: m.displayName }));
    refreshFamily();
  }

  async function repair(m) {
    var r = await api('POST', '/members/' + encodeURIComponent(m.username) + '/repair', {});
    F.toast(r.ok ? F.t('family.member.repaired', { name: m.displayName }) : F.errorOf(r), !r.ok);
  }

  function memberDevicesSheet(m, devices) {
    var list = el('ul', { class: 'fam-list' });
    devices.forEach(function (d) {
      list.appendChild(deviceRow(d, { forget: '/devices/', after: function () { F.closeSheet(); refreshFamily(); } }));
    });
    var reset = m.joined ? el('button', { class: 'btn', type: 'button', onclick: function () { resetPassword(m); } }, F.icon('key'), F.t('family.member.reset_password')) : null;
    F.openSheet(F.t('family.member.devices_title', { name: m.displayName }), devices.length ? list : empty('phone', F.t(m.joined ? 'family.member.no_devices' : 'family.member.not_joined_devices', { name: m.displayName })),
      { sub: F.t('family.member.devices_sub', { name: m.displayName }), foot: [el('span'), reset] });
  }

  // The shared libraries a member sees; `onChange` hears every change.
  async function librariesPicker(current, onChange) {
    var reply = await api('GET', '/libraries');
    var shared = reply.ok ? reply.data.filter(function (l) { return !l.personal; }) : [];
    var picked = pickedLibraries(shared, current);
    var box = el('div', { class: 'set-card fam-rows' });
    var allSwitch = switchControl(picked.every, F.t('family.libraries.every'));
    var ids = el('div', { hidden: picked.every });
    var apart = el('div');
    var changed = function () { if (onChange) onChange(); };
    shared.forEach(function (l) {
      var check = switchControl(picked.ids.indexOf(l.id) >= 0, l.name);
      check.input.setAttribute('data-id', l.id);
      check.input.addEventListener('change', changed);
      (l.adminsOnly ? apart : ids).appendChild(setRow(l.name, l.adminsOnly ? F.t('family.libraries.admins_only', { path: l.path }) : l.path, check.node));
    });
    var inputs = function (part) { return Array.prototype.slice.call(part.querySelectorAll('input')); };
    var isOn = function (input) { return input.checked; };
    var idOf = function (input) { return Number(input.getAttribute('data-id')); };
    allSwitch.input.addEventListener('change', function () { ids.hidden = allSwitch.input.checked; changed(); });
    box.appendChild(setRow(F.t('family.libraries.every'), F.t('family.libraries.every_desc'), allSwitch.node));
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
    var asNew = F.t('family.accounts.new_help');
    var asTheyAre = F.t('family.accounts.existing_help');
    var help = el('span', { class: 'fam-help', 'aria-live': 'polite' }, asNew);
    var options = [el('option', { value: '' }, F.t('family.accounts.new'))].concat(accounts.map(function (account) {
      var name = account.name && account.name.toLowerCase() !== account.username ? account.name + ' (' + account.username + ')' : account.username;
      return el('option', { value: account.username }, name);
    }));
    var select = el('select', { class: 'set-input', id: 'new-account', onchange: function () {
      var picked = accounts.filter(function (account) { return account.username === select.value; })[0] || null;
      help.textContent = picked ? asTheyAre : asNew;
      onPick(picked);
    } }, options);
    return el('label', { class: 'fam-label', for: 'new-account' }, F.t('family.accounts.label'), select, help);
  }
  // ── end Account picker

  async function addMemberSheet() {
    var preset = 'Listener';
    var username = el('input', { class: 'set-input', id: 'new-username', autocapitalize: 'none', spellcheck: 'false', autocomplete: 'off', placeholder: 'alex', required: true });
    var displayName = el('input', { class: 'set-input', id: 'new-name', autocomplete: 'off', placeholder: F.t('family.add.name_example') });
    var presetHelp = el('p', { class: 'fam-help' }, presetWords(preset));
    var presets = [['Listener', F.t(ROLE_WORDS.Listener)], ['Member', F.t(ROLE_WORDS.Member)], ['Kid', F.t(ROLE_WORDS.Kid)]];
    if (session.role === 'Owner') presets.push(['CoAdmin', F.t(ROLE_WORDS.CoAdmin)]);
    var away = switchControl(true, F.t('family.add.away'));
    var error = el('p', { class: 'field-error', role: 'alert' });
    var loaded = await Promise.all([librariesPicker('All'), api('GET', '/accounts')]);
    var libraries = loaded[0];
    var accounts = loaded[1].ok && Array.isArray(loaded[1].data) ? loaded[1].data : [];
    var adopt = false;
    var submit = el('button', { class: 'btn btn-primary', type: 'submit', form: 'add-member' }, F.t('family.add.add'));
    var bringIn = function (on) {
      adopt = on;
      submit.textContent = on ? F.t('family.add.bring_in') : F.t('family.add.add');
    };
    username.addEventListener('input', function () { bringIn(false); });
    var usernameRules = F.t('family.add.username_rules');
    var usernameHelp = el('span', { class: 'fam-help' }, usernameRules);
    var who = accountPicker(accounts, function (account) {
      error.textContent = '';
      username.value = account ? account.username : '';
      username.readOnly = !!account;
      usernameHelp.textContent = account ? F.t('family.add.username_stays') : usernameRules;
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
        if (r.status === 409 && ((r.data && r.data.code === 'navidrome_account') || /already has a Navidrome account/.test(F.errorOf(r)))) bringIn(true);
        return;
      }
      inviteDialog(r.data.member, r.data);
      refreshFamily();
    } },
    who,
    el('div', { class: 'set-grid2' },
      el('label', { class: 'fam-label', for: 'new-name' }, F.t('family.add.name'), displayName, el('span', { class: 'fam-help' }, F.t('family.add.name_help'))),
      el('label', { class: 'fam-label', for: 'new-username' }, F.t('family.add.username'), username, usernameHelp)),
    el('div', { class: 'fam-label' }, F.t('family.add.can_do'), segmented(presets, preset, function (v) { preset = v; presetHelp.textContent = presetWords(v); }, F.t('family.add.plan')), presetHelp),
    rowsCard([setRow(F.t('family.add.away'), F.t('family.add.away_help'), away.node)]),
    el('div', { class: 'fam-label' }, F.t('family.add.shared_music'), libraries),
    error);
    F.openSheet(F.t('family.add.title'), form, { side: true, sub: F.t('family.add.sub'), foot: [el('button', { class: 'btn btn-ghost', type: 'button', onclick: F.closeSheet }, F.t('family.add.cancel')), submit] });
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
      F.t('family.edit.shared_warning'));
    var libraries = await librariesPicker(m.sharedLibraries, function () { syncShared(); });
    var syncShared = function () {
      var shared = values.musicGoesTo === 'Shared';
      sharedWarning.hidden = !(shared && !libraries.seesEvery());
      if (!storage) return;
      storage.input.disabled = shared;
      storage.help.textContent = shared ? F.t('family.edit.storage_unused') : storage.words;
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
            var sw = switchControl(values[f.key], F.t(f.title), function () { values[f.key] = sw.input.checked; });
            control = sw.node;
          } else if (f.kind === 'number') {
            control = el('input', { class: 'set-input fam-number', type: 'number', min: 0, step: 1, value: values[f.key], inputmode: 'numeric', 'aria-label': F.t(f.title), oninput: function () { values[f.key] = Math.max(0, parseInt(control.value, 10) || 0); } });
          } else {
            control = el('select', { class: 'set-input fam-select', 'aria-label': F.t(f.title), onchange: function () { values[f.key] = control.value; syncShared(); } },
              f.options.map(function (o) { return el('option', { value: o[0] }, F.t(o[1])); }));
            control.value = values[f.key];
          }
          var row = setRow(F.t(f.title), F.t(f.help), control);
          if (f.key === 'addToLibrary') F.append(row.querySelector('.set-info'), outsideNote('editor'));
          if (f.key === 'storageLimitGb') storage = { input: control, help: row.querySelector('.set-info-d'), words: F.t(f.help) };
          return row;
        });
        fields.appendChild(el('div', { class: 'fam-group' }, el('h3', { class: 'fam-group-title' }, F.t(group.title)), rowsCard(rows)));
      });
      syncShared();
    };
    drawFields();
    var presets = [['Listener', F.t(ROLE_WORDS.Listener)], ['Member', F.t(ROLE_WORDS.Member)], ['Kid', F.t(ROLE_WORDS.Kid)]];
    if (session.role === 'Owner' || m.preset === 'CoAdmin') presets.push(['CoAdmin', F.t(ROLE_WORDS.CoAdmin)]);
    var error = el('p', { class: 'field-error', role: 'alert' });
    var save = el('button', { class: 'btn btn-primary', type: 'submit', form: 'edit-member' }, F.t('family.edit.save'));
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
      F.toast(F.t('family.edit.saved'));
      refreshFamily();
    } },
    el('label', { class: 'fam-label', for: 'edit-name' }, F.t('family.add.name'), display),
    el('div', { class: 'fam-label' }, F.t('family.edit.start_from_plan'), segmented(presets, preset, function (v) {
      preset = v;
      presetHelp.textContent = presetWords(v);
      values = Object.assign({}, PRESET_ABILITIES[v]);
      drawFields();
    }, F.t('family.add.plan')), presetHelp),
    fields,
    el('div', { class: 'fam-group' }, el('h3', { class: 'fam-group-title' }, F.t('family.add.shared_music')), libraries, sharedWarning),
    el('p', { class: 'fam-help' }, F.t('family.edit.outside_quality')),
    error);
    F.openSheet(F.t('family.edit.title', { name: m.displayName }), form, { side: true, sub: F.t('family.edit.sub'), foot: [el('button', { class: 'btn btn-ghost', type: 'button', onclick: F.closeSheet }, F.t('family.add.cancel')), save] });
  }

  function removeSheet(m) {
    var files = 'keep';
    var keepAccount = switchControl(false, F.t('family.remove.keep_account'));
    var confirmInput = el('input', { class: 'set-input', id: 'confirm-name', autocapitalize: 'none', spellcheck: 'false', autocomplete: 'off' });
    var error = el('p', { class: 'field-error', role: 'alert' });
    var button = el('button', { class: 'btn btn-primary btn-destructive', type: 'submit', form: 'remove-member', disabled: true }, F.t('family.remove.button', { name: m.displayName }));
    var matches = function () { return confirmInput.value.trim().toLowerCase() === m.username.toLowerCase(); };
    confirmInput.addEventListener('input', function () {
      error.textContent = '';
      button.textContent = F.t('family.remove.button', { name: m.displayName });
      button.disabled = !matches();
    });
    var choices = [
      ['keep', F.t('family.remove.keep'), F.t('family.remove.keep_help')],
      ['promote', F.t('family.remove.promote'), F.t('family.remove.promote_help')],
      ['delete', F.t('family.remove.delete'), F.t('family.remove.delete_help')]
    ];
    var help = el('p', { class: 'fam-help' }, choices[0][2]);
    var cancel = el('button', { class: 'btn btn-ghost', type: 'button', onclick: F.closeSheet }, F.t('family.add.cancel'));
    var form = el('form', { class: 'fam-form', id: 'remove-member', onsubmit: async function (e) {
      e.preventDefault();
      if (!matches()) return;
      error.textContent = '';
      button.disabled = true;
      cancel.disabled = true;
      confirmInput.disabled = true;
      keepAccount.input.disabled = true;
      if (F.setSheetBusy) F.setSheetBusy(true);
      var r = await api('DELETE', '/members/' + encodeURIComponent(m.username), { confirm: confirmInput.value.trim(), files: files, keepAccount: keepAccount.input.checked });
      if (F.setSheetBusy) F.setSheetBusy(false);
      cancel.disabled = false;
      confirmInput.disabled = false;
      keepAccount.input.disabled = false;
      button.disabled = !matches();
      var serverDown = r.status >= 500;
      var refused = serverDown ? F.t('family.remove.busy') : !r.ok && r.status !== 404 ? F.errorOf(r) : '';
      if (refused && !stillOpen(sheet, form)) return F.toast(refused, true);
      if (refused) {
        error.textContent = refused;
        if (serverDown) button.textContent = F.t('family.remove.try_again');
        return;
      }
      if (stillOpen(sheet, form)) F.closeSheet();
      F.toast(r.status === 202 ? F.t('family.remove.moving', { name: m.displayName }) : F.t('family.remove.gone', { name: m.displayName }));
      refreshFamily();
    } },
    el('div', { class: 'fam-label' }, F.t('family.remove.their_songs'), segmented(choices.map(function (c) { return [c[0], c[1]]; }), files, function (v) {
      files = v;
      help.textContent = choices.filter(function (c) { return c[0] === v; })[0][2];
    }, F.t('family.remove.their_songs')), help),
    rowsCard([setRow(F.t('family.remove.keep_account'), F.t('family.remove.keep_account_help'), keepAccount.node)]),
    el('label', { class: 'fam-label', for: 'confirm-name' }, F.t('family.remove.type_to_confirm', { username: m.username }), confirmInput),
    error);
    var sheet = F.openSheet(F.t('family.remove.title', { name: m.displayName }), form, { sub: F.t('family.remove.sub'), foot: [cancel, button] });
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
      return F.t('family.inbox.library_full', { used: F.bytes(m.storageUsedBytes), limit: F.t('family.size.gb', { size: m.storageLimitGb }) });
    };
    var list = el('ul', { class: 'fam-list' });
    replies[0].data.forEach(function (request) {
      list.appendChild(requestRow(request, { fullFor: fullFor, decide: async function (r, approve, note) {
        var answer = await api('POST', '/requests/' + encodeURIComponent(r.id) + (approve ? '/approve' : '/decline'), { note: note });
        if (!answer.ok) return F.toast(F.errorOf(answer), true);
        F.toast(approve ? F.t('family.inbox.approved') : F.t('family.inbox.declined'));
        session.pending = Math.max(0, (session.pending || 1) - 1);
        route();
      } }));
    });
    var filters = segmented([
      ['Pending', F.t('family.inbox.filter_pending')],
      ['Approved', F.t('family.inbox.filter_approved')],
      ['Done', F.t('family.inbox.filter_done')],
      ['Declined', F.t('family.inbox.filter_declined')],
      ['Failed', F.t('family.inbox.filter_failed')],
      ['All', F.t('family.inbox.filter_all')]
    ], filter, function (v) {
      location.hash = '#/inbox?state=' + v;
    }, F.t('family.inbox.show'));
    F.clear(main);
    F.append(main, [
      pageHeader('checkCircle', F.t(VIEWS_INFO.inbox[0]), F.t('family.inbox.desc')),
      outsideWords('inbox') ? el('p', { class: 'notice fam-gap', role: 'status' }, outsideWords('inbox')) : null,
      el('div', { class: 'fam-toolbar' }, filters),
      card(null, null, null, replies[0].data.length ? list
        : empty('checkCircle', filter === 'Pending' ? F.t('family.inbox.empty_pending') : F.t('family.inbox.empty')))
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
      pageHeader('plugs', F.t(VIEWS_INFO['all-devices'][0]), F.t('family.all_devices.desc')),
      card(null, null, null, replies[0].data.length ? list : empty('plugs', F.t('family.all_devices.empty'), el('a', { class: 'btn', href: '#/members' }, F.t('family.all_devices.open_members')))),
      el('p', { class: 'fam-help fam-gap' }, F.t('family.all_devices.remove_help'))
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
        var approve = switchControl(p.approveAdditions, F.t('family.playlists.approve_to', { playlist: p.name }), async function () {
          var r = await api('PUT', '/playlists/' + encodeURIComponent(p.id), { approveAdditions: approve.input.checked });
          if (!r.ok) { approve.input.checked = !approve.input.checked; return F.toast(F.errorOf(r), true); }
          F.toast(approve.input.checked ? F.t('family.playlists.additions_wait') : F.t('family.playlists.anyone_adds'));
        });
        side.appendChild(el('span', { class: 'fam-inline-switch' }, el('span', { class: 'fam-row-meta' }, F.t('family.playlists.approve')), approve.node));
      }
      if (session.manager || mine) {
        side.appendChild(el('button', { class: 'btn btn-sm btn-ghost', type: 'button', onclick: async function () {
          var name = window.prompt(F.t('family.playlists.new_name'), p.name);
          if (!name || !name.trim()) return;
          var r = await api('PUT', '/playlists/' + encodeURIComponent(p.id), { name: name.trim() });
          if (!r.ok) return F.toast(F.errorOf(r), true);
          viewPlaylists(main);
        } }, F.t('family.playlists.rename')));
      }
      if (session.manager) {
        side.appendChild(el('button', { class: 'btn btn-sm btn-ghost btn-danger', type: 'button', onclick: async function () {
          if (!confirmIn(F.t('family.playlists.delete_confirm', { playlist: p.name }))) return;
          var r = await api('DELETE', '/playlists/' + encodeURIComponent(p.id));
          if (!r.ok) return F.toast(F.errorOf(r), true);
          viewPlaylists(main);
        } }, F.t('family.playlists.delete')));
      }
      list.appendChild(el('li', { class: 'fam-row stack' },
        el('span', { class: 'fam-row-ico', 'aria-hidden': 'true' }, F.icon('playlist')),
        el('div', { class: 'fam-row-main' },
          el('div', { class: 'fam-row-title' }, p.name),
          el('div', { class: 'fam-row-meta' }, F.plural('family.playlists.meta', p.songCount, { creator: p.createdBy }))),
        side));
    });
    var name = el('input', { class: 'set-input', placeholder: F.t('family.playlists.name_example'), 'aria-label': F.t('family.playlists.name_label') });
    var canEdit = !session.abilities || session.abilities.familyPlaylistsEdit;
    var create = canEdit ? el('form', { class: 'set-inline fam-create', onsubmit: async function (e) {
      e.preventDefault();
      if (!name.value.trim()) { name.focus(); return; }
      var r = await api('POST', '/playlists', { name: name.value.trim() });
      if (!r.ok) return F.toast(F.errorOf(r), true);
      F.toast(F.t('family.playlists.made', { playlist: r.data.name }));
      viewPlaylists(main);
    } }, name, el('button', { class: 'btn btn-primary', type: 'submit' }, F.icon('plus'), F.t('family.playlists.make'))) : null;
    F.clear(main);
    F.append(main, [
      pageHeader('playlist', F.t(VIEWS_INFO.playlists[0]), F.t('family.playlists.desc')),
      card(null, null, null, create,
        reply.data.length ? list : empty('playlist', canEdit ? F.t('family.playlists.empty_edit') : F.t('family.playlists.empty')))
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
          el('div', { class: 'fam-row-title' }, s.songTitle || F.t('family.activity.a_song')),
          el('div', { class: 'fam-row-meta' }, s.username + ' · ' + s.device)),
        el('div', { class: 'fam-row-side' }, placeBadge(s.place), badge(s.kbps ? F.t('family.activity.kbps', { kbps: s.kbps }) : F.t('family.activity.original')))));
    });
    var queue = el('ul', { class: 'fam-list' });
    load.queue.forEach(function (q) {
      queue.appendChild(el('li', { class: 'fam-row' }, el('div', { class: 'fam-row-main' }, el('div', { class: 'fam-row-title' }, q.username)), el('div', { class: 'fam-row-side' }, badge(F.t('family.activity.waiting', { waiting: q.waiting })))));
    });
    // The helper's slots, or a plain note when it did not answer (never zeros it did not say).
    var shim = load.shim;
    var helper = shim
      ? [stat(F.num(shim.active), F.t('family.activity.outside_streaming')), stat(shim.limit ? F.t('family.activity.of', { running: shim.ytdlpRunning, limit: shim.limit }) : F.num(shim.ytdlpRunning), F.t('family.activity.lookups'))]
      : el('div', { class: 'fam-stat' }, el('strong', null, F.t('family.activity.helper_silent')), el('span', { class: 'fam-row-meta' }, F.t('family.activity.helper_what')));
    F.clear(main);
    F.append(main, [
      pageHeader('drives', F.t(VIEWS_INFO.activity[0]), F.t('family.activity.desc')),
      card(null, null, null, el('div', { class: 'fam-stats' },
        stat(F.num(load.streams.length), F.t('family.activity.streams')),
        helper,
        stat(F.t('family.activity.kbps', { kbps: load.uploadKbps }), F.t('family.activity.sent_out')))),
      el('div', { class: 'fam-grid two' },
        card(F.t('family.activity.playing_now'), null, null, load.streams.length ? streams : empty('radio', F.t('family.activity.nothing_playing'))),
        card(F.t('family.activity.downloads_waiting'), null, null, load.queue.length ? queue : empty('tray', F.t('family.activity.no_downloads'))))
    ]);
  }

  // ── The invite popup ─────────────────────────────────────────────────────────────────
  // Who it is for and how long the link works at the top; whether they listen away from home;
  // the two ways side by side (stacked on narrow screens), the QR code for someone here and the
  // link for someone somewhere else; what happens next; and a footer with Done.

  function doneButton() {
    return el('button', { class: 'btn btn-primary fam-done', type: 'button', onclick: F.closeSheet }, F.t('family.invite.done'));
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
      el('h3', { class: 'fam-way-title' }, F.t('family.invite.here', { name: name })),
      F.qrCard(link),
      el('figcaption', null, F.t('family.invite.scans', { name: name })));
  }

  function farPanel(answer, choice, link, name, regenerate) {
    var row = F.linkRow(link, F.t('family.common.copy_link'), { title: F.t('family.invite.share_title'), text: F.t('family.invite.share_text') });
    var line = function (words) { return el('p', { class: 'fam-pop-line' }, words); };
    if (choice !== 'home') return way(F.t('family.invite.elsewhere', { name: name }), [line(F.t('family.invite.send_message')), row]);
    if (answer.awayAllowed === false) return way(F.t('family.invite.send_to', { name: name }), [line(F.t('family.invite.home_only_member', { name: name })), row]);
    if (answer.anywhereAvailable) return way(F.t('family.invite.send_to', { name: name }), [line(F.t('family.invite.home_wifi_pick')), row]);
    return way(F.t('family.invite.send_to', { name: name }), [line(F.t('family.invite.home_wifi')), row, addressBlock(regenerate)]);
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
      el('p', { class: 'visually-hidden' }, F.t('family.invite.loading')));
  }

  // One plain line and a retry button, with Octo's reason under it when it gave one.
  function errorLine(line, reply, retry) {
    var reason = reply && reply.data && reply.data.error;
    return el('div', { class: 'fam-pop-error', role: 'alert' },
      el('span', { class: 'fam-pop-error-ico' }, F.icon('warning')),
      el('div', { class: 'fam-pop-error-text' },
        el('p', { class: 'fam-pop-error-line' }, line),
        reason ? el('p', { class: 'fam-help' }, reason) : null),
      el('button', { class: 'btn btn-sm', type: 'button', onclick: retry }, F.icon('retry'), F.t('family.invite.retry')));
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
        ? (answer.anywhereAvailable ? F.t('family.invite.uses', { address: answer.publicUrl }) : F.t('family.invite.needs_address_first'))
        : answer.awayAllowed === false ? F.t('family.invite.uses_home', { host: hostOf(homeBase) })
          : F.t('family.invite.home_address', { name: forName })));
    if (answer.awayAllowed === false) {
      return el('div', { class: 'fam-where-wrap' },
        el('p', { class: 'fam-choice-note' }, F.icon('house'),
          el('span', null, forName ? F.t('family.invite.home_only_named', { name: forName }) : F.t('family.invite.home_only_account'))),
        uses);
    }
    var id = 'fam-where-' + (++whereCount);
    var options = [['anywhere', F.t('family.invite.anywhere'), 'globe'], ['home', F.t('family.invite.only_home'), 'house']];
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
      missing ? el('span', { class: 'fam-where-info', title: F.t('family.invite.needs_address') }, F.icon('info'), el('span', { class: 'visually-hidden' }, F.t('family.invite.needs_address_hidden'))) : null,
      el('span', { class: 'fam-where-check', 'aria-hidden': 'true' }, F.icon('check')));
      buttons.push(button);
      group.appendChild(button);
    });
    return el('div', { class: 'fam-where-wrap' },
      el('p', { class: 'fam-where-label', id: id }, F.t('family.invite.away_question', { name: forName })),
      group,
      uses);
  }

  function addressBlock(regenerate) {
    return el('section', { class: 'fam-needs-address' },
      el('h3', { class: 'fam-needs-title' }, F.icon('globe'), F.t('family.invite.set_address_first')),
      el('p', { class: 'fam-help' }, F.t('family.invite.address_help')),
      session.owner
        ? el('div', { class: 'fam-stack' },
          el('div', null, el('a', { class: 'btn btn-sm', href: dashboardLink(OUTSIDE_ADDRESS), target: '_blank', rel: 'noopener' }, F.icon('out'), F.t('family.invite.set_on_server'))),
          addressField(function (url, words) { if (url && regenerate) regenerate(words); }))
        : el('p', { class: 'fam-help' }, F.t('family.invite.ask_address')));
  }

  function pickDefault(answer) {
    return answer.anywhereAvailable ? 'anywhere' : 'home';
  }

  // Reset password: after a plain confirmation, the member's password stops working at once and
  // the invite popup shows their new sign-in link.
  async function resetPassword(m) {
    if (!confirmIn(F.t('family.invite.reset_confirm', { name: m.displayName }))) return;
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
    pop.title.textContent = reset ? F.t('family.invite.title_reset', { name: name }) : F.t('family.invite.title', { name: name });
    var again = el('button', { class: 'btn btn-ghost', type: 'button', onclick: function () { load(); } }, F.icon('retry'), F.t('family.invite.new_link'));
    footer(pop, again, done);
    pop.onClose(function () { if (currentView() === 'overview') route(); });

    function lifetime(days) {
      days = Number(days) || 7;
      return F.plural('family.invite.lifetime', days);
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
          ? F.t('family.invite.next_reset', { name: name })
          : F.t('family.invite.next_join', { name: name }))]);
    }

    async function load() {
      var mine = ++turn;
      again.disabled = true;
      pop.sub.textContent = F.t('family.invite.making');
      F.clear(pop.body).appendChild(skeleton());
      var r = await api('POST', '/members/' + encodeURIComponent(m.username) + (reset ? '/reset' : '/invite'), {});
      if (!pop.isOpen() || mine !== turn) return;
      again.disabled = false;
      if (!r.ok) {
        pop.sub.textContent = '';
        F.clear(pop.body).appendChild(errorLine(F.t('family.invite.make_failed'), r, load));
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
      holder.appendChild(el('p', { class: 'notice notice-error', role: 'alert' }, F.t('family.listening.failed')));
      return;
    }
    listeningPage = window.OctoListening.mount(holder, {
      title: everyone ? F.t('family.nav.everyone_listening') : F.t('family.nav.listening'),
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
    document.title = (VIEWS_INFO[view] ? F.t(VIEWS_INFO[view][0]) + ' · ' : '') + F.t('family.frame.brand');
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
  var booted = false;
  function speak() {
    F.speakPage(F.t('family.frame.brand'));
    if (!booted) {
      booted = true;
      handoff().then(start);
      return;
    }
    F.closeSheet();
    if (session) route();
    else renderSignIn();
  }
  window.addEventListener('hashchange', function () { F.closeSheet(); closeDrawer(); route(); });
  window.OctoI18n.start({ render: speak });
})();
