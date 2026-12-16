// Octo Connect's surfaces in the web player: the Devices button and popover, the banner shown
// while this browser controls another device, the banner that asks for a click when the
// browser blocked sound, the Remote control settings rows, and the plain words for every
// answer a move or a command can bring back.
(function (root) {
  'use strict';

  const IDLE_UNLATCH_MS = 10 * 60 * 1000;
  const MOVE_QUEUE_MAX = 400;
  const AWAY_UNLATCH_MS = 5 * 60 * 1000;
  const UNLATCH_CHECK_MS = 30 * 1000;
  const TICK_MS = 250;
  const TRIGGERS = ['dock-devices-btn', 'topbar-devices', 'imm-devices'];
  const DEVICE_NOTE = Object.freeze({ showArt: false, mark: 'device' });

  const MOVE_WORDS = {
    target_unresponsive: to => `${to} didn't respond. It may be asleep or offline.`,
    target_offline: to => `${to} is offline.`,
    target_busy: to => `${to} is busy. Try again in a moment.`,
    target_cannot_play: to => `${to} can't play music from here.`,
    target_failed: to => `${to} couldn't start playing.`,
    autoplay_blocked: to => `${to} needs a click before it plays. Open Octo there and press play.`,
    all_tracks_local: (to, from) => `These songs are only on ${from}, so they can't play on ${to}.`,
    outside_music_disabled: to => `${to} can't play songs from outside your library.`,
    radio_not_transferable: to => `This station can't move to ${to}. Save it on the server first.`,
    nothing_playing: () => 'Nothing is playing to move.',
    already_there: to => `${to} already has this music. Choose Control to play or pause it there.`,
    source_offline: (to, from) => `${from} went offline.`,
    transfer_expired: to => `${to} answered too late, so the music stayed where it was.`,
    not_connected: () => 'Octo is reconnecting. Try again in a moment.',
    rate_limited: () => 'Too many taps. Try again in a moment.',
    unreachable: () => "Octo isn't answering. Check your connection.",
  };

  function moveWords(code, to, from) {
    const words = MOVE_WORDS[code];
    return words ? words(to, from) : `Playback couldn't move to ${to}.`;
  }

  function commandWords(code, device) {
    if (code === 'timeout' || code === 'target_offline' || code === 'unreachable') return `${device} didn't respond. It may be asleep or offline.`;
    if (code === 'stale_revision') return `Queue updated on ${device}. Try again.`;
    if (code === 'autoplay_blocked') return `${device} needs a click before it plays.`;
    if (code === 'remote_off') return `Remote control is off on ${device}.`;
    if (code === 'station_not_found' || code === 'radio_not_transferable') return `This station can't play on ${device}.`;
    if (code === 'not_found') return `${device} couldn't find those songs.`;
    if (code === 'rate_limited') return 'Too many taps. Try again in a moment.';
    return `${device} couldn't do that.`;
  }

  function volumeWords(device, volume, muted = false) {
    const level = muted ? 'Muted' : `${Math.round(Math.max(0, Math.min(1, Number(volume) || 0)) * 100)}%`;
    if (!device) return { label: 'Volume', value: level, readout: '' };
    return { label: `${device} volume`, value: level, readout: `${device} · ${level}` };
  }

  function subtitleOf(device) {
    if (device.online === false) return 'Reconnecting…';
    const current = device.current;
    if (!current) return 'Idle';
    const label = current.kind === 'radio'
      ? (current.stationName || current.title || 'Radio')
      : [current.title, current.artist].filter(Boolean).join(' · ');
    return device.playing ? label : `Paused · ${label}`;
  }

  function onDeviceNote(device, opts = {}) {
    if (!device) return { end: '.', opts };
    const { track, artUrl, ...rest } = opts;
    return { end: ` on ${device}`, opts: { ...rest, ...DEVICE_NOTE } };
  }

  function platformIcon(platform) {
    if (platform === 'web') return 'pi-globe';
    if (platform === 'desktop') return 'pi-monitor';
    if (platform === 'android' || platform === 'ios') return 'pi-phone';
    return 'pi-device';
  }

  function chipsFor(choice) {
    if (choice.primary === 'choose') return [['control', 'Control', true], ['moveThere', 'Move playback there', false]];
    if (choice.primary === 'control') return [['control', 'Control', false]];
    if (choice.primary === 'moveHere' || choice.primary === 'moveThere') return [[choice.primary, choice.hint, false]];
    return [];
  }

  function deviceState(view, settings, status, selfName) {
    if (!settings.enabled) return { kind: 'disabled' };
    if (status !== 'online') return { kind: 'offline', connecting: status === 'connecting' };
    const self = view.devices.find(d => d.deviceId === view.selfDeviceId) || { deviceId: view.selfDeviceId, name: selfName, platform: 'web', online: true };
    const others = view.devices.filter(d => d.deviceId !== view.selfDeviceId);
    const active = view.devices.find(d => d.deviceId === view.activeDeviceId) || null;
    return { kind: others.length ? 'devices' : 'alone', self, others, active };
  }

  function rowChoice(device, { selfId, activeId, selfPlaying, targetId }) {
    const isSelf = device.deviceId === selfId;
    if (isSelf) {
      if (targetId) return { primary: 'moveHere', hint: 'Move playback here' };
      if (activeId && activeId !== selfId) return { primary: 'moveHere', hint: 'Move playback here' };
      return { primary: 'none', hint: selfPlaying ? 'Playing here' : '' };
    }
    if (device.online === false) return { primary: 'none', hint: '' };
    if (device.deviceId === targetId) return { primary: 'none', hint: 'Controlling' };
    if (device.playing && selfPlaying && !targetId) return { primary: 'choose', hint: '' };
    if (device.playing || device.current) return { primary: 'control', hint: 'Control' };
    return { primary: 'moveThere', hint: `Move playback to ${device.name || 'this device'}` };
  }

  function createConnectUi({
    doc,
    connect,
    remote,
    identity,
    getSettings,
    setSettings,
    supported,
    signedIn,
    localSnapshot,
    playHere,
    renderChrome,
    renderTick,
    toast,
    esc,
    clampPopover,
    backLayers = null,
    onRenamed = null,
    pauseDevice = null,
    timers = null,
    now = () => Date.now(),
  } = {}) {
    const $ = id => doc.getElementById(id);
    const later = timers?.setTimeout || ((fn, ms) => setTimeout(fn, ms));
    const every = timers?.setInterval || ((fn, ms) => setInterval(fn, ms));
    const stopEvery = timers?.clearInterval || (id => clearInterval(id));
    const stopLater = timers?.clearTimeout || (id => clearTimeout(id));
    let moving = false;
    let trigger = null;
    let tick = null;
    let unlatch = null;
    let pausedSince = 0;
    let hiddenSince = 0;
    let blockedFrom = '';
    let blockedFromId = '';
    let unlatchedFrom = null;
    let pressing = false;
    let renderLater = false;
    let announcedId = '';
    const seenLater = [];
    const siblings = new Set();
    const tabs = typeof root.BroadcastChannel === 'function' ? new root.BroadcastChannel('octo-connect-tabs') : null;

    const openedAt = now();

    function announce() {
      const id = connect.getView().selfDeviceId;
      if (!tabs || !id || id === announcedId) return;
      announcedId = id;
      tabs.postMessage({ type: 'hello', id, openedAt });
    }

    function heard(message) {
      if (!message?.id) return;
      if (message.id === connect.getView().selfDeviceId) {
        if (message.type !== 'hello') return;
        if (Number(message.openedAt) <= openedAt) {
          identity.renewTab();
          announcedId = '';
          connect.reconnect();
        } else {
          tabs.postMessage({ type: 'hello', id: message.id, openedAt });
        }
        return;
      }
      if (message.type === 'bye') {
        siblings.delete(message.id);
      } else if (message.type === 'hello' && !siblings.has(message.id)) {
        siblings.add(message.id);
        const id = connect.getView().selfDeviceId;
        if (id) tabs.postMessage({ type: 'hello', id, openedAt });
      } else {
        return;
      }
      renderPopover();
    }

    function selfWord() {
      return 'browser';
    }

    function deviceName(id) {
      const view = connect.getView();
      if (!id || id === view.selfDeviceId) return `this ${selfWord()}`;
      const d = view.devices.find(x => x.deviceId === id);
      return d?.name || 'the other device';
    }

    function syncButtons() {
      const show = supported() && signedIn();
      const view = connect.getView();
      const targetId = remote.targetId();
      const elsewhere = Boolean(view.activeDeviceId && view.activeDeviceId !== view.selfDeviceId);
      const label = targetId ? `Devices. Controlling ${deviceName(targetId)}` : 'Devices';
      for (const id of TRIGGERS) {
        const btn = $(id);
        if (!btn) continue;
        btn.hidden = !show;
        btn.classList.toggle('is-active', Boolean(targetId || elsewhere));
        btn.setAttribute('aria-label', label);
        btn.setAttribute('aria-expanded', String(isOpen() && trigger === btn));
      }
    }

    function syncBanner() {
      const banner = $('connect-banner');
      if (!banner) return;
      const targetId = remote.targetId();
      banner.hidden = !targetId;
      doc.body.classList.toggle('is-controlling', Boolean(targetId));
      if (!targetId) return;
      const name = remote.device()?.name || deviceName(targetId);
      const label = $('connect-banner-label');
      const away = connect.getStatus() !== 'online' || remote.device()?.online === false;
      if (label) label.textContent = away ? `Controlling ${name} · Reconnecting…` : `Controlling ${name}`;
      const title = $('queue-drawer-title');
      if (title) title.textContent = `Up Next on ${name}`;
    }

    function syncQueueTitle() {
      if (remote.targetId()) return;
      const title = $('queue-drawer-title');
      if (title && title.textContent !== 'Up Next') title.textContent = 'Up Next';
    }

    function syncAutoplay() {
      const bar = $('connect-autoplay');
      if (!bar) return;
      bar.hidden = !blockedFrom;
      const label = $('connect-autoplay-label');
      if (label && blockedFrom) label.textContent = `Music from ${blockedFrom} is ready here.`;
      const pause = $('connect-autoplay-pause');
      if (pause) {
        pause.hidden = !blockedFromId;
        pause.textContent = blockedFromId ? `Pause ${blockedFrom}` : '';
      }
    }

    function rowHtml(device, choice, { self = false, active = false } = {}) {
      const name = esc(device.name || (self ? identity.name : 'Device'));
      const sub = self && !device.current ? '' : esc(subtitleOf(device));
      const badge = self
        ? `<span class="connect-badge">This ${selfWord()}</span>`
        : (siblings.has(device.deviceId) ? '<span class="connect-badge">Other tab</span>' : '');
      const check = active ? '<svg class="ic connect-check" aria-hidden="true"><use href="#pi-check"/></svg>' : '';
      const offline = device.online === false;
      const chips = chipsFor(choice).map(([act, label, primary]) => `<button type="button" class="connect-chip${primary ? ' is-primary' : ''}" role="menuitem" data-connect-act="${act}" data-device="${esc(device.deviceId)}">${esc(label)}</button>`);
      const note = !chips.length && choice.hint ? `<span class="connect-row-hint">${esc(choice.hint)}</span>` : '';
      const classes = ['connect-row', active ? 'is-active' : '', offline ? 'is-offline' : '', chips.length ? '' : 'is-static'].filter(Boolean).join(' ');
      return `
        <div class="${classes}" role="group" aria-label="${name}">
          <svg class="ic connect-row-icon" aria-hidden="true"><use href="#${platformIcon(self ? 'web' : device.platform)}"/></svg>
          <span class="connect-row-text">
            <span class="connect-row-name">${name}${badge}</span>
            ${sub ? `<span class="connect-row-sub">${sub}</span>` : ''}
            ${note}
            ${chips.length ? `<span class="connect-row-actions">${chips.join('')}</span>` : ''}
          </span>
          ${check}
        </div>`;
    }

    function popoverHtml() {
      const settings = getSettings();
      const view = connect.getView();
      const state = deviceState(view, settings, connect.getStatus(), identity.name);
      const targetId = remote.targetId();
      const local = localSnapshot();
      const head = state.kind === 'devices' || state.kind === 'alone'
        ? (state.active && state.active.deviceId !== view.selfDeviceId
          ? `${state.active.playing ? 'Playing' : 'Paused'} ${siblings.has(state.active.deviceId)
            ? 'in your other tab'
            : `on ${esc(state.active.name || 'another device')}`}`
          : `Ready on this ${selfWord()}`)
        : 'Octo devices';
      const parts = [`<div class="connect-head"><span class="connect-head-title">${head}</span></div>`];
      const empty = (icon, title, detail, button) => `
          <div class="connect-empty">
            <div class="connect-empty-line">
              <svg class="ic" aria-hidden="true"><use href="#${icon}"/></svg>
              <div><p class="connect-empty-title">${title}</p><p class="connect-empty-detail">${detail}</p></div>
            </div>
            ${button}
          </div>`;
      if (state.kind === 'disabled') {
        parts.push(empty('pi-device', 'Remote control is off', 'Turn it on to see and control your other Octo devices.',
          '<button type="button" class="connect-chip is-primary" data-connect-act="turnOn">Turn on</button>'));
      } else if (state.kind === 'offline' && ['signed_out', 'revoked'].includes(connect.getStopReason?.())) {
        parts.push(connect.getStopReason() === 'revoked'
          ? empty('pi-device', 'This device was removed', 'It was signed out from your account. Sign in again to use it.', '')
          : empty('pi-device', 'Signed out of this server', 'Sign in again to see your other Octo devices.', ''));
      } else if (state.kind === 'offline') {
        parts.push(state.connecting
          ? empty('pi-device', 'Connecting…', 'Looking for your other Octo devices.', '')
          : empty('pi-device', "You're offline", 'Reconnect to see your other Octo devices.',
            '<button type="button" class="connect-chip is-primary" data-connect-act="retry">Retry</button>'));
      } else {
        const ctx = {
          selfId: view.selfDeviceId,
          activeId: view.activeDeviceId,
          selfPlaying: Boolean(local.playing),
          targetId,
        };
        parts.push('<div class="connect-list">');
        parts.push(rowHtml({ ...state.self, name: identity.name }, rowChoice(state.self, ctx), {
          self: true,
          active: !targetId && (view.activeDeviceId === view.selfDeviceId || (!view.activeDeviceId && local.playing)),
        }));
        for (const device of state.others) {
          parts.push(rowHtml(device, rowChoice(device, ctx), { active: device.deviceId === view.activeDeviceId || device.deviceId === targetId }));
        }
        parts.push('</div>');
        if (state.kind === 'alone') {
          parts.push('<p class="connect-note">No other devices online. Open Octo on another device signed into the same server and account.</p>');
        }
      }
      if (targetId) {
        parts.push(`
          <div class="menu-sep" role="separator"></div>
          <button type="button" class="menu-item" role="menuitem" data-connect-act="release">
            <svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg><span>Stop controlling</span>
          </button>`);
      }
      return parts.join('');
    }

    function isOpen() {
      const pop = $('connect-popover');
      return Boolean(pop && !pop.hidden);
    }

    function renderPopover() {
      const pop = $('connect-popover');
      if (!pop || pop.hidden) return;
      if (pressing) {
        renderLater = true;
        return;
      }
      const focused = doc.activeElement && pop.contains(doc.activeElement)
        ? `${doc.activeElement.dataset?.connectAct || ''}|${doc.activeElement.dataset?.device || ''}`
        : '';
      pop.innerHTML = popoverHtml();
      if (focused) {
        const [act, device] = focused.split('|');
        const again = Array.from(pop.querySelectorAll('[data-connect-act]'))
          .find(el => el.dataset.connectAct === act && (el.dataset.device || '') === device);
        again?.focus();
      }
    }

    function items() {
      const pop = $('connect-popover');
      return pop ? Array.from(pop.querySelectorAll('button:not([disabled])')) : [];
    }

    function place(pop) {
      const narrow = root.matchMedia?.('(max-width: 768px)').matches;
      clampPopover(pop, trigger, narrow ? root.innerWidth - 24 : 340);
      const dock = trigger?.closest?.('#player-dock');
      if (!dock) return;
      const top = dock.getBoundingClientRect().top;
      if (pop.offsetTop + pop.offsetHeight > top - 8) {
        pop.style.top = `${Math.max(12, Math.round(top - pop.offsetHeight - 8))}px`;
        pop.style.transformOrigin = 'bottom right';
      }
    }

    function open(from, viaKeyboard = true) {
      const pop = $('connect-popover');
      if (!pop) return;
      trigger = from || $('dock-devices-btn');
      pop.hidden = false;
      pop.classList.remove('is-closing');
      pop.innerHTML = popoverHtml();
      place(pop);
      backLayers?.open('connect-popover', () => close());
      syncButtons();
      if (!pop.hasAttribute('tabindex')) pop.setAttribute('tabindex', '-1');
      ((viaKeyboard ? items()[0] : null) || pop).focus();
    }

    function close({ restoreFocus = true } = {}) {
      const pop = $('connect-popover');
      if (!pop || pop.hidden) return;
      pop.hidden = true;
      backLayers?.closed('connect-popover');
      const from = trigger;
      trigger = null;
      syncButtons();
      if (restoreFocus && from && from.isConnected && !from.hidden) from.focus();
    }

    function toggle(from, viaKeyboard = true) {
      if (isOpen()) close();
      else open(from, viaKeyboard);
    }

    function report(result, toId, fromId) {
      const to = deviceName(toId);
      const from = deviceName(fromId);
      if (!result?.ok) {
        const retry = result?.errorCode === 'target_unresponsive' || result?.errorCode === 'unreachable';
        toast(moveWords(result?.errorCode, to, from), 'error', retry ? { actionLabel: 'Retry', onAction: () => move(toId, fromId) } : {});
        return false;
      }
      const notes = [];
      const skipped = Number(result.skippedLocalCount) || 0;
      if (skipped === 1) notes.push(`1 song stayed on ${from}.`);
      if (skipped > 1) notes.push(`${skipped} songs stayed on ${from}.`);
      const albumTimerHere = fromId === connect.getView().selfDeviceId && localSnapshot().sleepMode === 'endOfAlbum';
      if (result.sleepTimerDropped || albumTimerHere) notes.push(`Sleep timer didn't move to ${to}.`);
      const total = fromId === connect.getView().selfDeviceId ? (localSnapshot().queue?.length || 0) : 0;
      if (total > MOVE_QUEUE_MAX) notes.push(`Only ${MOVE_QUEUE_MAX} of ${total} songs moved.`);
      toast(notes.length ? `Playing on ${to}. ${notes.join(' ')}` : `Playing on ${to}`, 'info', DEVICE_NOTE);
      return true;
    }

    async function move(toId, fromId) {
      if (moving) return null;
      const view = connect.getView();
      const from = fromId || remote.targetId()
        || (localSnapshot().playing ? view.selfDeviceId : view.activeDeviceId)
        || view.selfDeviceId;
      moving = true;
      const slow = later(() => toast(`Moving playback to ${deviceName(toId)}…`, 'info', DEVICE_NOTE), 700);
      let result;
      try {
        result = await connect.transfer(toId, { fromDeviceId: from, play: true });
      } finally {
        moving = false;
        stopLater(slow);
      }
      if (report(result, toId, from)) {
        if (toId === view.selfDeviceId) remote.release();
        else remote.control(toId);
      }
      sync();
      return result;
    }

    function moveHere() {
      return move(connect.getView().selfDeviceId);
    }

    function act(name, deviceId) {
      if (name === 'turnOn') {
        setSettings({ ...getSettings(), enabled: true });
        renderPopover();
        return;
      }
      if (name === 'retry') {
        connect.resume();
        renderPopover();
        return;
      }
      if (name === 'release') {
        remote.release();
        close();
        return;
      }
      if (name === 'control') {
        remote.control(deviceId);
        close();
        return;
      }
      if (name === 'moveThere') {
        close();
        move(deviceId, !remote.targetId() && localSnapshot().playing ? connect.getView().selfDeviceId : undefined);
        return;
      }
      if (name === 'moveHere') {
        close();
        moveHere();
      }
    }

    function onPopoverClick(ev) {
      const btn = ev.target.closest?.('[data-connect-act]');
      if (!btn) return;
      ev.preventDefault();
      act(btn.dataset.connectAct, btn.dataset.device || '');
    }

    function onPopoverKey(ev) {
      if (ev.key !== 'ArrowDown' && ev.key !== 'ArrowUp' && ev.key !== 'Home' && ev.key !== 'End') return;
      const list = items();
      if (!list.length) return;
      ev.preventDefault();
      const at = list.indexOf(doc.activeElement);
      const next = ev.key === 'Home' ? 0
        : ev.key === 'End' ? list.length - 1
          : ev.key === 'ArrowDown' ? (at + 1) % list.length
            : (at < 0 ? list.length - 1 : (at - 1 + list.length) % list.length);
      list[next].focus();
    }

    function onDocKey(ev) {
      if (!isOpen() || ev.key !== 'Escape') return;
      ev.preventDefault();
      ev.stopImmediatePropagation();
      close();
    }

    function onDocClick(ev) {
      if (!isOpen()) return;
      const pop = $('connect-popover');
      if (pop.contains(ev.target)) return;
      if (ev.target.closest?.('[data-connect-open]')) return;
      close({ restoreFocus: false });
    }

    function renderRemote() {
      const snap = remote.snapshot();
      if (snap) renderChrome(snap);
    }

    function syncTick() {
      const want = Boolean(remote.targetId());
      if (want && tick === null) {
        tick = every(() => {
          const snap = remote.snapshot();
          if (snap) renderTick(snap);
        }, TICK_MS);
      } else if (!want && tick !== null) {
        stopEvery(tick);
        tick = null;
      }
    }

    function checkUnlatch() {
      const d = remote.device();
      if (!d) return;
      if (d.playing) {
        pausedSince = 0;
        return;
      }
      const t = now();
      if (!pausedSince) pausedSince = t;
      const awayLong = hiddenSince && t - hiddenSince >= AWAY_UNLATCH_MS;
      if (t - pausedSince >= IDLE_UNLATCH_MS || awayLong) {
        const id = d.deviceId;
        const name = d.name || 'the other device';
        remote.release();
        unlatchedFrom = { id, name };
        if (!doc.hidden) tellUnlatched();
      }
    }

    function tellUnlatched() {
      if (!unlatchedFrom) return;
      const { id, name } = unlatchedFrom;
      unlatchedFrom = null;
      toast(`Switched back to this ${selfWord()}. ${name} was paused.`, 'info', {
        ...DEVICE_NOTE,
        actionLabel: `Control ${name}`,
        onAction: () => {
          if (connect.getView().devices.some(dev => dev.deviceId === id)) remote.control(id);
        },
      });
    }

    function tellWhenSeen(text, opts = {}) {
      seenLater.push({ text, opts });
      if (!doc.hidden) tellSeen();
    }

    function tellSeen() {
      for (const note of seenLater.splice(0)) toast(note.text, 'info', { ...DEVICE_NOTE, ...note.opts });
    }

    function movedAway(id, name) {
      const view = connect.getView();
      if (!id || id === view.selfDeviceId || moving) return;
      if (getSettings().enabled && remote.targetId() !== id) remote.control(id);
      tellWhenSeen(`Playback moved to ${name || deviceName(id)}`);
    }

    function notice(text, info = {}) {
      if (info.kind === 'moved' && info.byDeviceId) {
        movedAway(info.byDeviceId, info.byDeviceName);
        return;
      }
      tellWhenSeen(text);
    }

    function syncUnlatch() {
      if (remote.targetId() && unlatch === null) unlatch = every(checkUnlatch, UNLATCH_CHECK_MS);
      if (!remote.targetId() && unlatch !== null) {
        stopEvery(unlatch);
        unlatch = null;
        pausedSince = 0;
      }
    }

    function sync() {
      announce();
      syncButtons();
      syncBanner();
      syncQueueTitle();
      syncTick();
      syncUnlatch();
      renderPopover();
    }

    function remoteChanged(info = {}) {
      if (info.lost) {
        toast(info.name
          ? `${info.name} went offline. Controls are back on this ${selfWord()}.`
          : `Switched back to this ${selfWord()}`, 'info', DEVICE_NOTE);
      }
      if (remote.targetId()) renderRemote();
      else renderChrome(localSnapshot());
      sync();
    }

    function remoteFailed(device, action, result) {
      toast(commandWords(result.errorCode, device.name || 'The other device'), 'error', {
        showArt: false,
        actionLabel: result.retry && result.errorCode === 'timeout' ? 'Retry' : undefined,
        onAction: result.retry && result.errorCode === 'timeout' ? () => result.retry() : undefined,
      });
    }

    function playBlocked(fromName, fromId = '') {
      blockedFrom = fromName || 'Another device';
      blockedFromId = fromId && typeof pauseDevice === 'function' ? fromId : '';
      syncAutoplay();
    }

    function clearBlocked() {
      if (!blockedFrom) return;
      blockedFrom = '';
      syncAutoplay();
    }

    function settingsHtml() {
      const settings = getSettings();
      const custom = identity.customName;
      return `
        <div class="settings-group" id="connect-settings">
          <div class="settings-group-title">Devices</div>
          <div class="settings-card">
            <div class="settings-row">
              <div class="settings-label-wrap">
                <div class="settings-label" id="connect-set-enabled-label">Remote control</div>
                <div class="settings-note">Control playback across your devices signed into this server.</div>
              </div>
              <label class="switch"><input type="checkbox" data-connect-set="enabled" aria-labelledby="connect-set-enabled-label"${settings.enabled ? ' checked' : ''} /><span class="switch-track"></span></label>
            </div>
            <div class="settings-row settings-row-nested"${settings.enabled ? '' : ' hidden'}>
              <div class="settings-label-wrap">
                <div class="settings-label" id="connect-set-pause-label">Pause when another device plays</div>
                <div class="settings-note">Music stops here when you press play on another device.</div>
              </div>
              <label class="switch"><input type="checkbox" data-connect-set="pauseWhenElsewhere" aria-labelledby="connect-set-pause-label"${settings.pauseWhenElsewhere ? ' checked' : ''} /><span class="switch-track"></span></label>
            </div>
            <div class="settings-row settings-row-nested"${settings.enabled ? '' : ' hidden'}>
              <div class="settings-label-wrap">
                <label class="settings-label" for="connect-device-name">Device name</label>
                <div class="settings-note">How this browser shows on your other devices.</div>
              </div>
              <input type="text" class="settings-text" id="connect-device-name" data-connect-set="name" maxlength="64" autocomplete="off" spellcheck="false" placeholder="${esc(identity.fallbackName)}" value="${esc(custom)}" />
            </div>
          </div>
        </div>`;
    }

    function bindSettings(pane) {
      const group = pane?.querySelector('#connect-settings');
      if (!group || group.dataset.bound) return;
      group.dataset.bound = '1';
      group.querySelectorAll('[data-connect-set]').forEach(input => {
        const key = input.dataset.connectSet;
        if (key === 'name') {
          input.addEventListener('change', () => {
            identity.setName(input.value);
            input.value = identity.customName;
            connect.resume();
            onRenamed?.();
            sync();
          });
          return;
        }
        input.addEventListener('change', () => {
          setSettings({ ...getSettings(), [key]: Boolean(input.checked) });
          if (key === 'enabled') {
            group.querySelectorAll('.settings-row-nested').forEach(row => { row.hidden = !input.checked; });
          }
        });
      });
    }

    function bind() {
      for (const id of TRIGGERS) {
        const btn = $(id);
        if (!btn) continue;
        btn.dataset.connectOpen = '1';
        btn.setAttribute('aria-haspopup', 'menu');
        btn.setAttribute('aria-controls', 'connect-popover');
        btn.addEventListener('click', ev => {
          ev.stopPropagation();
          toggle(btn, ev.detail === 0);
        });
      }
      const pop = $('connect-popover');
      pop?.addEventListener('click', onPopoverClick);
      pop?.addEventListener('keydown', onPopoverKey);
      pop?.addEventListener('pointerdown', () => { pressing = true; });
      const letGo = () => {
        if (!pressing) return;
        pressing = false;
        if (!renderLater) return;
        renderLater = false;
        later(renderPopover, 0);
      };
      doc.addEventListener('pointerup', letGo, true);
      doc.addEventListener('pointercancel', letGo, true);
      doc.addEventListener('click', onDocClick);
      doc.addEventListener('keydown', onDocKey, true);
      $('connect-banner-here')?.addEventListener('click', () => moveHere());
      $('connect-banner-release')?.addEventListener('click', () => remote.release());
      $('connect-banner-open')?.addEventListener('click', ev => {
        ev.stopPropagation();
        toggle($('connect-banner-open'));
      });
      $('connect-autoplay-play')?.addEventListener('click', () => {
        clearBlocked();
        playHere();
      });
      $('connect-autoplay-dismiss')?.addEventListener('click', () => clearBlocked());
      $('connect-autoplay-pause')?.addEventListener('click', () => {
        const id = blockedFromId;
        const name = blockedFrom;
        clearBlocked();
        Promise.resolve(pauseDevice?.(id)).then(result => {
          if (result && !result.ok) toast(commandWords(result.errorCode, name), 'error', { showArt: false });
        });
      });
      doc.addEventListener('visibilitychange', () => {
        hiddenSince = doc.hidden ? now() : 0;
        if (!doc.hidden) {
          tellUnlatched();
          tellSeen();
        }
      });
      if (tabs) {
        tabs.onmessage = ev => heard(ev.data);
        root.addEventListener?.('pagehide', () => {
          const id = connect.getView().selfDeviceId || announcedId;
          if (id) tabs.postMessage({ type: 'bye', id });
          announcedId = '';
        });
      }
      later(sync, 0);
    }

    return {
      bind,
      sync,
      open,
      close,
      isOpen,
      act,
      popoverHtml,
      move,
      moveHere,
      movedAway,
      notice,
      remoteChanged,
      remoteFailed,
      playBlocked,
      clearBlocked,
      settingsHtml,
      bindSettings,
      deviceName,
    };
  }

  root.OctoConnectUi = {
    IDLE_UNLATCH_MS,
    AWAY_UNLATCH_MS,
    moveWords,
    commandWords,
    volumeWords,
    onDeviceNote,
    platformIcon,
    chipsFor,
    subtitleOf,
    deviceState,
    rowChoice,
    createConnectUi,
  };
})(typeof window !== 'undefined' ? window : globalThis);
