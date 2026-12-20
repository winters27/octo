// Octo Connect's surfaces in the web player: the Devices button and popover (with the Earlier
// places), the strip above the player that says where the person's music is or was with one tap
// that takes it here (or, while this browser controls another device, the controlling strip),
// the banner that asks for a click when the browser blocked sound, the Remote control settings
// rows, and the plain words for every answer a move or a command can bring back. The strip's
// offer comes from a pure deriveOffer() shared case for case with the apps
// (tests/fixtures/connect-offers.json) and a ConnectOffers state owner beside it.
(function (root) {
  'use strict';

  const IDLE_UNLATCH_MS = 10 * 60 * 1000;
  const MOVE_QUEUE_MAX = 400;
  const AWAY_UNLATCH_MS = 5 * 60 * 1000;
  const UNLATCH_CHECK_MS = 30 * 1000;
  const TICK_MS = 250;
  const TRIGGERS = ['dock-devices-btn', 'topbar-devices', 'imm-devices'];
  const DEVICE_NOTE = Object.freeze({ showArt: false, mark: 'device' });
  const DAY_MS = 24 * 60 * 60 * 1000;

  const OFFER_RULES = Object.freeze({
    PAUSED_AGE_SHOWN_MS: 10 * 60 * 1000,
    RESUME_MAX_AGE_MS: 7 * DAY_MS,
    EARLIER_MAX_AGE_MS: 30 * DAY_MS,
    BLIP_MS: 5000,
    HELD_OLD_MS: 30000,
    SAVED_WAIT_MS: 3000,
    SAVED_AFTER_PLACE_MS: 60000,
    TAP_WAIT_MS: 5000,
    MOVING_GIVE_UP_MS: 8000,
    STARTING_WORDS_MS: 3000,
    LOST_CLEAR_MS: 10 * 60 * 1000,
    DISMISSALS_KEPT: 32,
    TICK_MS: 1000,
    TICK_IDLE_MS: 60000,
  });

  const WORDS = Object.freeze({
    'connect.playing_on': 'Playing on {device}',
    'connect.paused_on': 'Paused on {device}',
    'connect.last_played_on': 'Last played on {device}',
    'connect.last_played_elsewhere': 'Last played on another device',
    'connect.song_at': '{song} · {place} in',
    'connect.resume': 'Resume',
    'connect.not_now': 'Not now',
    'connect.resume_here': 'Resume here',
    'connect.earlier': 'Earlier',
    'connect.moving_here': 'Moving playback here...',
    'connect.moving_to': 'Moving playback to {device}...',
    'connect.starting_here': 'Still starting here...',
    'connect.starting_on': 'Still starting on {device}...',
    'action.cancel': 'Cancel',
    'connect.device_offline': '{device} went offline',
    'connect.play_here_from': 'Play here from {place}',
    'connect.play_here': 'Play here',
    'connect.move_here': 'Move playback here',
    'connect.control': 'Control',
    'connect.play_separately': 'Play separately',
    'connect.play_separately_note': 'Play here without pausing other devices, or being paused by them.',
    'connect.separate_badge': 'Separate',
    'connect.cant_reach': "Can't reach your server. Try again in a moment.",
    'connect.err_no_place': "The place on {device} isn't saved anymore.",
    'connect.err_target_slow': '{device} took too long to start, so the music stayed where it was.',
    'connect.err_target_slow_here': 'This device took too long to start, so the music stayed where it was.',
    'time.just_now': 'Just now',
    'time.min_ago': '{count} min ago',
    'time.hr_ago': '{count} hr ago',
    'time.yesterday': 'Yesterday',
    'time.days_ago': '{count} days ago',
  });

  function words(key, vars = {}) {
    return String(WORDS[key] ?? key).replace(/\{(\w+)\}/g, (whole, name) => (name in vars ? String(vars[name]) : whole));
  }

  function placeText(ms) {
    const total = Math.max(0, Math.floor((Number(ms) || 0) / 1000));
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    const s = String(total % 60).padStart(2, '0');
    return h > 0 ? `${h}:${String(m).padStart(2, '0')}:${s}` : `${m}:${s}`;
  }

  function ageText(ms) {
    const age = Math.max(0, Number(ms) || 0);
    if (age < 60000) return words('time.just_now');
    if (age < 3600000) return words('time.min_ago', { count: Math.floor(age / 60000) });
    if (age < DAY_MS) return words('time.hr_ago', { count: Math.floor(age / 3600000) });
    if (age < 2 * DAY_MS) return words('time.yesterday');
    return words('time.days_ago', { count: Math.floor(age / DAY_MS) });
  }

  function placeTrackId(place) {
    return place?.current?.trackId ?? null;
  }

  function placeKey(place) {
    return `${place.baseDeviceId}|${place.session}`;
  }

  function savedKey(changedMs) {
    return `saved|${changedMs}`;
  }

  function offerKey(shown) {
    if (shown.place) return `${shown.kind}|${placeKey(shown.place)}`;
    if (shown.kind === 'saved') return savedKey(shown.saved.changedMs);
    if (shown.kind === 'lost') return `lost|${shown.lost.base ?? shown.lost.deviceId}`;
    return shown.kind;
  }

  function offerNoticeKey(code) {
    if (code === 'no_place') return 'connect.err_no_place';
    if (code === 'target_slow') return 'connect.err_target_slow_here';
    if (code === 'unreachable' || code === 'not_connected' || code === 'cant_reach') return 'connect.cant_reach';
    return null;
  }

  function utf8(text) {
    const out = [];
    for (const ch of String(text)) {
      const c = ch.codePointAt(0);
      if (c < 0x80) out.push(c);
      else if (c < 0x800) out.push(0xc0 | (c >> 6), 0x80 | (c & 63));
      else if (c < 0x10000) out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
      else out.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 63), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
    }
    return out;
  }

  function fnv1a(text) {
    let hash = 0x811c9dc5;
    for (const byte of utf8(text)) hash = Math.imul((hash ^ byte) >>> 0, 0x01000193) >>> 0;
    return hash.toString(16).padStart(8, '0');
  }

  function savedQueueStandsAlone(trackId, changedMs, others) {
    if (!others.length) return true;
    if (trackId && others.some(row => placeTrackId(row) === trackId)) return false;
    const newest = Math.max(...others.map(row => Number(row.playedAtServerMs) || 0));
    return changedMs > newest + OFFER_RULES.SAVED_AFTER_PLACE_MS;
  }

  function sourceOf(input) {
    if (input.connect !== 'on' || !input.hasPlaces) return null;
    const serverNow = input.serverNow ?? input.now;
    if (input.status === 'online' && Array.isArray(input.live)) return { rows: input.live, live: true, serverNow };
    const notOnlineFor = input.notOnlineSince === null || input.notOnlineSince === undefined ? 0 : input.now - input.notOnlineSince;
    const stillLive = atMs => notOnlineFor < OFFER_RULES.BLIP_MS && input.now - atMs <= OFFER_RULES.HELD_OLD_MS;
    if (input.held) return { rows: input.held.rows || [], live: stillLive(input.held.atMs), serverNow };
    if (input.cached) {
      const c = input.cached;
      return { rows: c.places || [], live: stillLive(c.deviceWallMs), serverNow: c.serverNowMs + (input.now - c.deviceWallMs) };
    }
    return null;
  }

  function selfBaseOf(input) {
    return input.selfBase || input.cached?.selfBase || null;
  }

  const NO_OFFER = Object.freeze({ kind: 'none' });

  function deriveOffer(input) {
    if (input.moving) return { kind: 'moving', name: input.moving.name ?? null };
    if (input.lost) return { kind: 'lost', lost: input.lost, playHere: Boolean(input.lost.base && input.lost.trackId) };
    if (input.controlling) return NO_OFFER;
    const source = sourceOf(input);
    const self = selfBaseOf(input);
    const dismissed = new Set(input.dismissed || []);
    const latest = source?.rows?.[0];
    if (latest && latest.baseDeviceId !== self && !input.selfPlaying && !dismissed.has(placeKey(latest))) {
      const age = Math.max(0, source.serverNow - (Number(latest.playedAtServerMs) || 0));
      const live = source.live && Boolean(latest.live);
      if (live && latest.playing) return { kind: 'playing', place: latest };
      if (age <= OFFER_RULES.RESUME_MAX_AGE_MS) {
        if (live) return { kind: 'paused', place: latest, ageMs: age > OFFER_RULES.PAUSED_AGE_SHOWN_MS ? age : null };
        return { kind: 'last_played', place: latest, ageMs: age };
      }
    }
    return savedOffer(input, source, self, dismissed) || NO_OFFER;
  }

  function savedOffer(input, source, self, dismissed) {
    const saved = input.saved;
    if (!saved || saved.own || input.selfPlaying || dismissed.has(savedKey(saved.changedMs))) return null;
    const serverNow = source?.serverNow ?? input.serverNow ?? input.now;
    if (serverNow - saved.changedMs > OFFER_RULES.RESUME_MAX_AGE_MS) return null;
    if (input.connect === 'on' && input.hasPlaces) {
      const others = (source?.rows || []).filter(row => row.baseDeviceId !== self);
      if (!savedQueueStandsAlone(saved.trackId ?? null, saved.changedMs, others)) return null;
      const since = input.notOnlineSince ?? input.now;
      const waiting = input.status !== 'online' && !input.held && !input.cached && input.now - since < OFFER_RULES.SAVED_WAIT_MS;
      if (waiting) return null;
    }
    return { kind: 'saved', saved };
  }

  function earlierPlaces(input) {
    const source = sourceOf(input);
    if (!source) return [];
    const self = selfBaseOf(input);
    return source.rows.filter(row => row.baseDeviceId !== self
      && !(source.live && row.live)
      && source.serverNow - (Number(row.playedAtServerMs) || 0) <= OFFER_RULES.EARLIER_MAX_AGE_MS);
  }

  function samePlaces(a, b) {
    if (!a || !b) return a === b;
    const still = row => JSON.stringify(row.live ? { ...row, positionMs: 0, positionAtServerMs: 0, playedAtServerMs: 0 } : row);
    return a.length === b.length && a.every((row, i) => still(row) === still(b[i]));
  }

  function readJson(local, key) {
    try {
      const text = local?.getItem(key);
      return text ? JSON.parse(text) : null;
    } catch {
      return null;
    }
  }

  function createOfferStore(local, server, username) {
    const name = fnv1a(`${server}|${username}`);
    const cacheKey = `connect-places-${name}`;
    const dismissedKey = `connect-dismissed-${name}`;
    const write = (key, value) => {
      try {
        local?.setItem(key, JSON.stringify(value));
      } catch {}
    };
    const drop = key => {
      try {
        local?.removeItem(key);
      } catch {}
    };
    return {
      name,
      cacheKey,
      dismissedKey,
      readCache() {
        const cache = readJson(local, cacheKey);
        return cache && Array.isArray(cache.places) && cache.places.length ? cache : null;
      },
      writeCache: cache => write(cacheKey, cache),
      deleteCache: () => drop(cacheKey),
      readDismissed() {
        const keys = readJson(local, dismissedKey);
        return Array.isArray(keys) ? keys.map(String) : [];
      },
      writeDismissed: keys => write(dismissedKey, keys),
      forget() {
        drop(cacheKey);
        drop(dismissedKey);
      },
    };
  }

  function createOffers({
    connect,
    now = () => Date.now(),
    timers = null,
    capabilities = () => ({}),
    startLocal = async () => ({ ok: false, errorCode: 'failed' }),
    abandonStart = () => {},
    cancelStart = () => {},
    onChange = null,
  } = {}) {
    const later = timers?.setTimeout || ((fn, ms) => setTimeout(fn, ms));
    const cancel = timers?.clearTimeout || (id => clearTimeout(id));
    const HERE = Object.freeze({ name: null });
    let on = false;
    let hasPlaces = false;
    let status = 'offline';
    let notOnlineSince = now();
    let serverOffset = null;
    let selfBase = null;
    let live = null;
    let held = null;
    let cached = null;
    let selfPlaying = false;
    let controlling = false;
    let moving = null;
    let lost = null;
    let saved = null;
    let dismissed = [];
    let store = null;
    let generation = 0;
    let pending = false;
    let giveUp = null;
    let starting = null;
    let ownStart = false;
    let movingSince = null;
    let movingName = '';
    let lostClear = null;
    let tick = null;
    let notice = null;
    let offer = NO_OFFER;
    let shownKey = offerKey(NO_OFFER);
    let earlier = [];

    function input() {
      const at = now();
      return {
        connect: on ? 'on' : 'off',
        hasPlaces,
        status,
        now: at,
        serverNow: serverOffset === null ? null : at + serverOffset,
        notOnlineSince,
        selfBase,
        live,
        held,
        cached,
        selfPlaying: selfPlaying || Boolean(starting),
        controlling,
        moving: moving || (starting ? HERE : null),
        lost,
        saved,
        dismissed: dismissed.slice(),
      };
    }

    function noteMoving(at) {
      if (offer.kind !== 'moving') {
        movingSince = null;
        return;
      }
      const name = offer.name ?? '';
      if (movingSince === null || name !== movingName) movingSince = at;
      movingName = name;
    }

    function refresh(nextNotice) {
      const i = input();
      offer = deriveOffer(i);
      noteMoving(i.now);
      if (offer.kind !== 'moving' && offerKey(offer) !== shownKey) {
        shownKey = offerKey(offer);
        notice = null;
      }
      if (nextNotice !== undefined) notice = nextNotice;
      earlier = earlierPlaces(i);
      if (tick !== null) cancel(tick);
      const busy = status !== 'online' || moving || pending || starting;
      const untilSlow = movingSince === null ? 0 : movingSince + OFFER_RULES.STARTING_WORDS_MS - i.now;
      const wait = busy ? OFFER_RULES.TICK_MS : OFFER_RULES.TICK_IDLE_MS;
      tick = later(() => refresh(), untilSlow > 0 ? Math.min(wait, untilSlow) : wait);
      onChange?.(offer);
    }

    function startingSlow() {
      return offer.kind === 'moving' && movingSince !== null && now() - movingSince >= OFFER_RULES.STARTING_WORDS_MS;
    }

    function remember(key) {
      dismissed = dismissed.filter(k => k !== key);
      dismissed.push(key);
      while (dismissed.length > OFFER_RULES.DISMISSALS_KEPT) dismissed.shift();
    }

    function dismiss(key) {
      remember(key);
      if (!key.startsWith('saved|') && saved) remember(savedKey(saved.changedMs));
      store?.writeDismissed(dismissed.slice());
    }

    function clearLost() {
      lost = null;
      if (lostClear !== null) cancel(lostClear);
      lostClear = null;
    }

    function cancelPending() {
      generation += 1;
      pending = false;
      ownStart = false;
      if (giveUp !== null) cancel(giveUp);
      giveUp = null;
      if (moving === HERE) moving = null;
    }

    function finishMove(nextNotice) {
      if (giveUp !== null) cancel(giveUp);
      giveUp = null;
      moving = null;
      pending = false;
      ownStart = false;
      refresh(nextNotice);
    }

    function quietCode(code) {
      return code === 'superseded' || code === 'autoplay_blocked';
    }

    function refuse(code, name, message = '') {
      if (ownStart && starting) abandonStart();
      finishMove(code === 'superseded' ? null : { code, device: name || null, message: message || '' });
    }

    function giveUpMove() {
      giveUp = null;
      cancelPending();
      connect.cancelSelfMoves?.();
      refresh({ code: 'cant_reach', device: null });
    }

    function startProblem(code, message = '') {
      if (moving !== HERE) return;
      finishMove(quietCode(code) ? null : { code, device: null, message: message || '' });
    }

    function startBegan(commandId = null, fromDeviceId = '') {
      const self = connect.getView?.()?.selfDeviceId || '';
      const ours = pending && moving === HERE && (commandId === null || (Boolean(self) && fromDeviceId === self));
      starting = { commandId: commandId ?? null };
      if (ours) {
        ownStart = true;
        if (giveUp !== null) cancel(giveUp);
        giveUp = null;
      }
      refresh();
    }

    function startEnded() {
      starting = null;
      refresh();
    }

    function cancelMove() {
      cancelPending();
      connect.cancelSelfMoves?.();
      cancelStart();
      notice = null;
      refresh();
    }

    async function awaitOnline() {
      const before = connect.drops?.() ?? 0;
      connect.reconnect();
      return connect.waitOnline ? connect.waitOnline(OFFER_RULES.TAP_WAIT_MS, before) : false;
    }

    async function send(gen, base, trackId, liveDeviceId, name) {
      moving = HERE;
      pending = true;
      refresh();
      if (giveUp !== null) cancel(giveUp);
      giveUp = later(() => {
        giveUp = null;
        if (gen === generation && moving === HERE) giveUpMove();
      }, OFFER_RULES.MOVING_GIVE_UP_MS);
      if (!hasPlaces) {
        const self = connect.getView().selfDeviceId;
        if (!liveDeviceId || !self) {
          finishMove();
          return false;
        }
        const moved = await connect.transfer(self, { fromDeviceId: liveDeviceId, play: true });
        if (gen !== generation) return false;
        if (moved?.ok) {
          finishMove();
          return true;
        }
        refuse(moved?.errorCode || 'failed', name, moved?.message);
        return false;
      }
      const reply = await connect.takeHere(base, trackId, capabilities());
      if (gen !== generation) return false;
      if (reply?.ok && reply.mode === 'moved') {
        finishMove();
        return true;
      }
      if (reply?.ok && reply.mode === 'local' && reply.action) {
        const result = await startLocal(reply.action);
        if (gen !== generation) return false;
        if (result?.ok) {
          finishMove();
          return true;
        }
        startProblem(result?.errorCode || 'failed', result?.message);
        return false;
      }
      if (reply?.errorCode === 'changed') {
        if (ownStart && starting) abandonStart();
        finishMove();
        return false;
      }
      refuse(reply?.errorCode || 'failed', name, reply?.message);
      return false;
    }

    async function take(gen, base, session, shownTrackId, liveDeviceId, name) {
      let trackId = shownTrackId;
      let deviceId = liveDeviceId;
      if (status !== 'online') {
        if (!on) return false;
        moving = HERE;
        pending = true;
        refresh();
        const online = await awaitOnline();
        if (gen !== generation) return false;
        moving = null;
        pending = false;
        if (!online) {
          refresh({ code: 'cant_reach', device: name || null });
          return false;
        }
        refresh();
        if (session !== null) {
          const fresh = offer.kind === 'playing' || offer.kind === 'paused' || offer.kind === 'last_played' ? offer.place : null;
          if (!fresh || fresh.baseDeviceId !== base || fresh.session !== session) return false;
          trackId = placeTrackId(fresh);
          deviceId = fresh.live ? fresh.deviceId : null;
        }
      }
      return send(gen, base, trackId, deviceId, name);
    }

    function launchTake(base, session, trackId, liveDeviceId, name) {
      cancelPending();
      notice = null;
      pending = true;
      const gen = generation;
      return take(gen, base, session, trackId, liveDeviceId, name).finally(() => {
        if (gen === generation) pending = false;
      });
    }

    function tap() {
      const shown = offer;
      if (shown.kind === 'playing' || shown.kind === 'paused' || shown.kind === 'last_played') {
        const p = shown.place;
        return launchTake(p.baseDeviceId, p.session, placeTrackId(p), p.deviceId || null, p.name);
      }
      if (shown.kind === 'lost' && shown.playHere) {
        const l = shown.lost;
        clearLost();
        return launchTake(l.base, null, l.trackId, null, l.name);
      }
      return null;
    }

    function takeEarlier(place) {
      return launchTake(place.baseDeviceId, null, placeTrackId(place), null, place.name);
    }

    function notNow() {
      const shown = offer;
      if (shown.kind === 'playing' || shown.kind === 'paused' || shown.kind === 'last_played') dismiss(placeKey(shown.place));
      else if (shown.kind === 'saved') dismiss(savedKey(shown.saved.changedMs));
      else if (shown.kind === 'lost') clearLost();
      notice = null;
      refresh();
    }

    function statusChanged(next) {
      const mapped = next === 'online' ? 'online' : next === 'connecting' ? 'connecting' : 'offline';
      const revoked = next === 'stopped' && connect.getStopReason?.() === 'revoked';
      if (mapped === status && !revoked) return;
      const at = now();
      if (status === 'online') {
        if (live) held = { rows: live, atMs: at };
        live = null;
        notOnlineSince = at;
      }
      if (mapped === 'online') {
        notOnlineSince = null;
        notice = null;
      }
      status = mapped;
      if (revoked) {
        on = false;
        held = null;
      }
      refresh();
    }

    function setAccount(next) {
      if (next === store) return;
      cancelPending();
      clearLost();
      moving = null;
      held = null;
      live = null;
      cached = null;
      selfBase = null;
      dismissed = [];
      notice = null;
      store = next || null;
      connect.cancelSelfMoves?.();
      if (store) {
        const cache = store.readCache();
        if (cache && on && !hasPlaces) store.deleteCache();
        else cached = cache;
        store.readDismissed().forEach(remember);
      }
      refresh();
    }

    function viewed(view) {
      statusChanged(connect.getStatus());
      if (status !== 'online') return;
      const at = now();
      const serverNowMs = Number(view?.serverNowMs) || 0;
      if (serverNowMs > 0) serverOffset = serverNowMs - at;
      if (view?.selfBaseDeviceId) selfBase = view.selfBaseDeviceId;
      const places = Array.isArray(view?.places) ? view.places : null;
      if (places) {
        live = places;
        held = null;
        if (lost?.base && places.some(p => p.baseDeviceId === lost.base && p.live)) clearLost();
        if (hasPlaces && store && !samePlaces(cached?.places, places)) {
          cached = { serverNowMs, deviceWallMs: at, selfBase: selfBase || '', places };
          store.writeCache(cached);
        }
      }
      refresh();
    }

    return {
      input,
      offer: () => offer,
      earlier: () => earlier,
      notice: () => notice,
      clearNotice() {
        notice = null;
        refresh();
      },
      setConnect(nextOn, nextHasPlaces) {
        on = Boolean(nextOn);
        hasPlaces = Boolean(nextHasPlaces);
        if (on && !hasPlaces) {
          cached = null;
          store?.deleteCache();
        }
        refresh();
      },
      setAccount,
      account: () => store,
      forget(account) {
        if (account === store) setAccount(null);
        account?.forget();
      },
      setSelfPlaying(playing) {
        if (selfPlaying === Boolean(playing)) return;
        selfPlaying = Boolean(playing);
        refresh();
      },
      setControlling(next) {
        if (controlling === Boolean(next)) return;
        controlling = Boolean(next);
        refresh();
      },
      setSaved(next) {
        saved = next || null;
        refresh();
      },
      lost(change) {
        lost = change;
        if (lostClear !== null) cancel(lostClear);
        lostClear = later(() => {
          lostClear = null;
          lost = null;
          refresh();
        }, OFFER_RULES.LOST_CLEAR_MS);
        refresh();
      },
      movingTo(name) {
        moving = name ? { name } : null;
        refresh();
      },
      movingHere: () => moving === HERE,
      startingHere: () => Boolean(starting),
      startingSlow,
      soundStarted() {
        if (moving === HERE) finishMove();
      },
      startProblem,
      startBegan,
      startEnded,
      cancel: cancelMove,
      personPlayed() {
        cancelPending();
        connect.cancelSelfMoves?.();
        clearLost();
        refresh();
      },
      notNow,
      tap,
      takeEarlier,
      viewed,
      statusChanged,
      refresh,
    };
  }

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
    target_slow: to => words('connect.err_target_slow', { device: to }),
    input_off: to => `${to} isn't on a speaker yet. Play the ${to} input in Music Assistant, then try again.`,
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
    if (code === 'input_off') return `${device} isn't on a speaker yet. Play the ${device} input in Music Assistant.`;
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
    if (platform === 'speaker') return 'pi-volume';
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

  function rowChoice(device, { selfId, activeId, activeHasMusic = true, selfPlaying, targetId, startingHere = false }) {
    const isSelf = device.deviceId === selfId;
    if (isSelf) {
      if (startingHere) return { primary: 'none', hint: '' };
      if (targetId) return { primary: 'moveHere', hint: 'Move playback here' };
      if (activeId && activeId !== selfId && activeHasMusic !== false) return { primary: 'moveHere', hint: 'Move playback here' };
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
    offers = null,
    unlockAudio = null,
    coverUrl = null,
    stripVisible = () => true,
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
    let syncedCount = 0;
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

    function movingWords(shown) {
      const slow = Boolean(offers?.startingSlow?.());
      if (shown.name) return words(slow ? 'connect.starting_on' : 'connect.moving_to', { device: shown.name });
      return words(slow ? 'connect.starting_here' : 'connect.moving_here');
    }

    function elsewhereWords() {
      const shown = offers?.offer();
      if (shown?.kind === 'moving' && shown.name) return { lit: true, text: movingWords(shown) };
      const view = connect.getView();
      const base = view.selfBaseDeviceId || '';
      const fromPlaces = (view.places || []).find(p => p.live && p.playing && p.baseDeviceId !== base);
      const fromDevices = view.devices.find(d => d.deviceId !== view.selfDeviceId && d.online !== false && d.playing);
      const playing = fromPlaces || fromDevices;
      if (playing) return { lit: true, text: words('connect.playing_on', { device: playing.name || 'another device' }) };
      const active = view.devices.find(d => d.deviceId === view.activeDeviceId && d.deviceId !== view.selfDeviceId);
      if (active && active.current) return { lit: false, text: words('connect.paused_on', { device: active.name || 'another device' }) };
      return { lit: false, text: '' };
    }

    function syncButtons() {
      const show = supported() && signedIn();
      const settings = getSettings();
      const separate = Boolean(settings.enabled && isSeparate(settings));
      const targetId = remote.targetId();
      const elsewhere = elsewhereWords();
      const baseLabel = targetId ? `Devices. Controlling ${deviceName(targetId)}` : (elsewhere.text ? `Devices. ${elsewhere.text}` : 'Devices');
      const label = separate ? `${baseLabel} · Playing separately` : baseLabel;
      const baseTitle = elsewhere.text && !targetId ? elsewhere.text : 'Devices';
      const title = separate ? `${baseTitle} · Playing separately` : baseTitle;
      for (const id of TRIGGERS) {
        const btn = $(id);
        if (!btn) continue;
        btn.hidden = !show;
        btn.classList.toggle('is-active', Boolean(targetId || elsewhere.lit));
        btn.classList.toggle('is-separate', separate);
        btn.setAttribute('aria-label', label);
        btn.setAttribute('title', title);
        btn.setAttribute('aria-expanded', String(isOpen() && trigger === btn));
      }
    }

    function syncBanner() {
      const banner = $('connect-banner');
      if (!banner) return;
      const targetId = remote.targetId();
      doc.body.classList.toggle('is-controlling', Boolean(targetId));
      const control = $('connect-banner-control');
      if (control) control.hidden = !targetId;
      const shown = targetId ? hideOffer() : syncOffer();
      banner.hidden = !targetId && !shown;
      measureStrips();
      if (!targetId) return;
      const name = remote.device()?.name || deviceName(targetId);
      const label = $('connect-banner-label');
      const away = connect.getStatus() !== 'online' || remote.device()?.online === false;
      if (label) label.textContent = away ? `Controlling ${name} · Reconnecting…` : `Controlling ${name}`;
      const title = $('queue-drawer-title');
      if (title) title.textContent = `Up Next on ${name}`;
    }

    function offerLines(shown) {
      const place = shown.place;
      const song = place?.current?.title || '';
      if (shown.kind === 'moving') return { head: movingWords(shown), age: '', sub: '' };
      if (shown.kind === 'lost') {
        const l = shown.lost;
        const sub = l.title ? (shown.playHere ? words('connect.song_at', { song: l.title, place: placeText(l.positionMs) }) : l.title) : '';
        return { head: words('connect.device_offline', { device: l.name || 'Another device' }), age: '', sub };
      }
      if (shown.kind === 'playing') {
        const artist = place.current?.artist || '';
        return { head: words('connect.playing_on', { device: place.name }), age: '', sub: artist ? `${song} · ${artist}` : song };
      }
      const sub = song ? words('connect.song_at', { song, place: placeText(place.positionMs) }) : '';
      const head = shown.kind === 'paused'
        ? words('connect.paused_on', { device: place.name })
        : (place.name ? words('connect.last_played_on', { device: place.name }) : words('connect.last_played_elsewhere'));
      return { head, age: shown.ageMs === null || shown.ageMs === undefined ? '' : ageText(shown.ageMs), sub };
    }

    function offerActions(shown) {
      const act = (name, label, primary = false) => `<button type="button" class="connect-strip-action${primary ? ' is-primary' : ''}" data-offer-act="${name}">${esc(label)}</button>`;
      if (shown.kind === 'playing') return [act('take', words('connect.move_here'), true), act('control', words('connect.control'))];
      if (shown.kind === 'paused' || shown.kind === 'last_played') return [act('take', words('connect.resume'), true)];
      if (shown.kind === 'lost' && shown.playHere) return [act('take', words('connect.play_here_from', { place: placeText(shown.lost.positionMs) }), true)];
      if (shown.kind === 'moving' && !shown.name) return [act('cancel', words('action.cancel'))];
      return [];
    }

    function noticeText(note) {
      if (!note) return '';
      if (note.code === 'not_playable' && note.message) return note.message;
      const key = offerNoticeKey(note.code);
      if (key) return words(key, { device: note.device || 'the other device' });
      return moveWords(note.code, `this ${selfWord()}`, note.device || 'the other device');
    }

    let shownKind = '';

    function hideOffer() {
      const strip = $('connect-offer');
      if (strip) strip.hidden = true;
      shownKind = '';
      return false;
    }

    function syncOffer() {
      const strip = $('connect-offer');
      if (!strip || !offers) return false;
      const shown = offers.offer();
      const note = offers.notice();
      const visible = shown.kind !== 'none' && shown.kind !== 'saved';
      if (!visible && !note) return hideOffer();
      strip.hidden = false;
      const lines = visible ? offerLines(shown) : { head: '', age: '', sub: '' };
      const set = (id, text) => {
        const el = $(id);
        if (el && el.textContent !== text) el.textContent = text;
        if (el) el.hidden = !text;
      };
      set('connect-offer-words', lines.head);
      set('connect-offer-age', lines.age);
      set('connect-offer-sub', lines.sub);
      set('connect-offer-notice', noticeText(note));
      const lead = $('connect-offer-lead');
      if (lead) {
        const place = shown.kind === 'playing' || shown.kind === 'paused' || shown.kind === 'last_played' ? shown.place : null;
        const art = place?.current?.coverArtId && typeof coverUrl === 'function' ? coverUrl(place.current.coverArtId) : '';
        const html = art
          ? `<img src="${esc(art)}" alt="" loading="lazy" decoding="async">`
          : `<svg class="ic" aria-hidden="true"><use href="#${platformIcon(place?.platform || shown.lost?.platform || '')}"/></svg>`;
        if (lead.dataset.html !== html) {
          lead.dataset.html = html;
          lead.innerHTML = html;
        }
      }
      const actions = $('connect-offer-actions');
      if (actions) {
        const html = visible ? offerActions(shown).join('') : '';
        if (actions.dataset.html !== html) {
          const hadFocus = Boolean(doc.activeElement && actions.contains?.(doc.activeElement));
          actions.dataset.html = html;
          actions.innerHTML = html;
          actions.hidden = !html;
          if (hadFocus) (actions.querySelector?.('[data-offer-act]') || strip).focus?.();
        }
      }
      const close = $('connect-offer-close');
      if (close) close.hidden = shown.kind === 'moving' && !note;
      const kind = visible ? shown.kind : 'notice';
      if (kind !== shownKind) {
        shownKind = kind;
        const place = shown.place || null;
        root.OctoConnect?.timingLine?.(`strip-shown ${kind}`, connect.serverNow?.() ?? now(), placeTrackId(place) || shown.lost?.trackId || '', place?.positionMs ?? shown.lost?.positionMs ?? 0);
      }
      return true;
    }

    function measureStrips() {
      const style = doc.body?.style;
      if (!style?.setProperty) return;
      const height = id => {
        const el = $(id);
        return el && !el.hidden ? Math.ceil(el.getBoundingClientRect?.().height || el.offsetHeight || 0) : 0;
      };
      const banner = height('connect-banner');
      const total = banner + height('connect-autoplay');
      style.setProperty('--banner-h', `${banner}px`);
      style.setProperty('--strip-h', `${total}px`);
      doc.body.classList.toggle('has-strip', total > 0);
    }

    function tapOffer() {
      unlockAudio?.();
      return offers?.tap() || null;
    }

    function isSeparate(settings = getSettings()) {
      return settings?.pauseWhenElsewhere === false;
    }

    function offerTakesBarPlay(trackId) {
      if (isSeparate()) return false;
      const shown = offers?.offer();
      if (!trackId || !shown || !['playing', 'paused', 'last_played'].includes(shown.kind)) return false;
      return String(placeTrackId(shown.place) || '') === String(trackId);
    }

    function onOfferClick(ev) {
      const btn = ev.target.closest?.('[data-offer-act]');
      if (!btn || !offers) return;
      ev.preventDefault();
      const name = btn.dataset.offerAct;
      if (name === 'take') {
        tapOffer();
        return;
      }
      if (name === 'cancel') {
        offers.cancel();
        return;
      }
      if (name === 'control') {
        const shown = offers.offer();
        if (shown.kind === 'playing' && shown.place.deviceId) remote.control(shown.place.deviceId);
        return;
      }
      if (name === 'dismiss') {
        if (offers.offer().kind === 'none') offers.clearNotice();
        else offers.notNow();
      }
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
      measureStrips();
    }

    function rowHtml(device, choice, { self = false, active = false, separate = false } = {}) {
      const name = esc(device.name || (self ? identity.name : 'Device'));
      const sub = self && !device.current ? '' : esc(subtitleOf(device));
      const sepBadge = separate ? `<span class="connect-badge is-separate">${esc(words('connect.separate_badge'))}</span>` : '';
      const badge = self
        ? `<span class="connect-badge">This ${selfWord()}</span>${sepBadge}`
        : (siblings.has(device.deviceId) ? `<span class="connect-badge">Other tab</span>${sepBadge}` : '');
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
      const separate = isSeparate(settings);
      const view = connect.getView();
      const state = deviceState(view, settings, connect.getStatus(), identity.name);
      const targetId = remote.targetId();
      const local = localSnapshot();
      const stoppedReason = connect.getStopReason?.();
      const otherPlaying = (state.kind === 'devices' || state.kind === 'alone')
        ? ((state.active && state.active.deviceId !== view.selfDeviceId && state.active.playing ? state.active : null)
          || state.others.find(d => d.online !== false && d.playing) || null)
        : null;
      const head = state.kind === 'devices' || state.kind === 'alone'
        ? (separate && local.playing && otherPlaying
          ? `Playing here · Also ${siblings.has(otherPlaying.deviceId)
            ? 'in your other tab'
            : `on ${esc(otherPlaying.name || 'another device')}`}`
          : (separate && local.playing
            ? 'Playing here'
            : (state.active && state.active.deviceId !== view.selfDeviceId
              ? `${state.active.playing ? 'Playing' : 'Paused'} ${siblings.has(state.active.deviceId)
                ? 'in your other tab'
                : `on ${esc(state.active.name || 'another device')}`}`
              : `Ready on this ${selfWord()}`)))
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
          activeHasMusic: Boolean(state.active?.playing || state.active?.current),
          selfPlaying: Boolean(local.playing),
          targetId,
          startingHere: Boolean(offers?.startingHere?.()),
        };
        parts.push('<div class="connect-list">');
        parts.push(rowHtml({ ...state.self, name: identity.name }, rowChoice(state.self, ctx), {
          self: true,
          active: !targetId && (view.activeDeviceId === view.selfDeviceId || (separate && Boolean(local.playing)) || (!view.activeDeviceId && Boolean(local.playing))),
          separate,
        }));
        for (const device of state.others) {
          parts.push(rowHtml(device, rowChoice(device, ctx), {
            active: device.deviceId === targetId
              || (device.deviceId === view.activeDeviceId && (!separate || !local.playing || Boolean(device.playing))),
            separate: separate && siblings.has(device.deviceId),
          }));
        }
        parts.push('</div>');
        if (state.kind === 'alone') {
          parts.push('<p class="connect-note">No other devices online. Open Octo on another device signed into the same server and account.</p>');
        }
      }
      const earlier = state.kind === 'disabled' ? [] : (offers?.earlier() || []);
      if (earlier.length) {
        const serverNow = offers.input().serverNow ?? now();
        parts.push(`<div class="menu-sep" role="separator"></div><p class="connect-earlier-title">${esc(words('connect.earlier'))}</p><div class="connect-list">`);
        for (const place of earlier) {
          const song = place.current?.title || '';
          const age = ageText(serverNow - (Number(place.playedAtServerMs) || 0));
          const sub = [song, placeText(place.positionMs), age].filter(Boolean).join(' · ');
          parts.push(`
            <div class="connect-row" role="group" aria-label="${esc(place.name || 'Device')}">
              <svg class="ic connect-row-icon" aria-hidden="true"><use href="#${platformIcon(place.platform)}"/></svg>
              <span class="connect-row-text">
                <span class="connect-row-name">${esc(place.name || 'Device')}</span>
                <span class="connect-row-sub">${esc(sub)}</span>
                <span class="connect-row-actions"><button type="button" class="connect-chip" role="menuitem" data-connect-act="resumeEarlier" data-device="${esc(place.baseDeviceId)}">${esc(words('connect.resume_here'))}</button></span>
              </span>
            </div>`);
        }
        parts.push('</div>');
      }
      if (targetId) {
        parts.push(`
          <div class="menu-sep" role="separator"></div>
          <button type="button" class="menu-item" role="menuitem" data-connect-act="release">
            <svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg><span>Stop controlling</span>
          </button>`);
      }
      const showSeparate = state.kind !== 'disabled'
        && !(state.kind === 'offline' && ['signed_out', 'revoked'].includes(stoppedReason));
      if (showSeparate) {
        parts.push(`
          <div class="connect-separate-footer">
            <button type="button" class="connect-separate-row" role="menuitemcheckbox" aria-checked="${separate ? 'true' : 'false'}" aria-labelledby="connect-pop-separate-label" aria-describedby="connect-pop-separate-note" data-connect-act="toggleSeparate">
              <span class="connect-separate-text">
                <span class="connect-separate-label" id="connect-pop-separate-label">${esc(words('connect.play_separately'))}</span>
                <span class="connect-separate-note" id="connect-pop-separate-note">${esc(words('connect.play_separately_note'))}</span>
              </span>
              <span class="switch-track${separate ? ' is-checked' : ''}" aria-hidden="true"></span>
            </button>
          </div>`);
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
      if (trigger && typeof clampPopover === 'function') place(pop);
      if (focused) {
        const [act, device] = focused.split('|');
        const again = Array.from(pop.querySelectorAll('[data-connect-act]'))
          .find(el => el.dataset.connectAct === act && (el.dataset.device || '') === device);
        again?.focus({ preventScroll: true });
      }
    }

    function items() {
      const pop = $('connect-popover');
      return pop ? Array.from(pop.querySelectorAll('button:not([disabled])')) : [];
    }

    function visibleTrigger() {
      const shown = el => {
        if (!el || el.hidden) return false;
        if (typeof el.getBoundingClientRect !== 'function') return true;
        const r = el.getBoundingClientRect();
        return r.width > 0 || r.height > 0;
      };
      if (shown(trigger)) return trigger;
      return [$('dock-devices-btn'), $('topbar-devices'), $('imm-devices')].find(shown) || null;
    }

    function place(pop) {
      const anchor = visibleTrigger();
      if (!anchor) return;
      const narrow = root.matchMedia?.('(max-width: 768px)').matches;
      const dock = anchor.closest?.('#player-dock');
      const rect = typeof anchor.getBoundingClientRect === 'function' ? anchor.getBoundingClientRect() : null;
      if (dock) {
        const top = dock.getBoundingClientRect().top;
        pop.style.maxHeight = `${Math.max(180, Math.round(top - 20))}px`;
        clampPopover(pop, anchor, narrow ? root.innerWidth - 24 : 340);
        if (pop.offsetTop + pop.offsetHeight > top - 8) {
          pop.style.top = `${Math.max(12, Math.round(top - pop.offsetHeight - 8))}px`;
          pop.style.transformOrigin = 'bottom right';
        }
        return;
      }
      if (rect && typeof root.innerHeight === 'number' && rect.bottom < root.innerHeight / 2) {
        const below = Math.max(180, Math.round(root.innerHeight - rect.bottom - 20));
        pop.style.maxHeight = `${below}px`;
        clampPopover(pop, anchor, narrow ? root.innerWidth - 24 : 340);
        pop.style.top = `${Math.round(rect.bottom + 8)}px`;
        pop.style.transformOrigin = 'top right';
        return;
      }
      pop.style.maxHeight = '';
      clampPopover(pop, anchor, narrow ? root.innerWidth - 24 : 340);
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
        if (result?.errorCode === 'superseded' || result?.errorCode === 'changed') return false;
        const retry = result?.errorCode === 'target_unresponsive' || result?.errorCode === 'unreachable';
        const slowHere = result?.errorCode === 'target_slow' && toId === connect.getView().selfDeviceId;
        toast(slowHere ? words('connect.err_target_slow_here') : moveWords(result?.errorCode, to, from), 'error', retry ? { actionLabel: 'Retry', onAction: () => move(toId, fromId) } : {});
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
        || (toId === view.selfDeviceId
          ? view.activeDeviceId
          : (localSnapshot().playing ? view.selfDeviceId : view.activeDeviceId))
        || view.selfDeviceId;
      moving = true;
      const here = toId === view.selfDeviceId;
      const slow = offers && stripVisible() ? null : later(() => toast(`Moving playback to ${deviceName(toId)}…`, 'info', DEVICE_NOTE), 700);
      if (here) unlockAudio?.();
      else offers?.movingTo(deviceName(toId));
      let result;
      try {
        result = await connect.transfer(toId, { fromDeviceId: from, play: true });
      } finally {
        moving = false;
        if (slow !== null) stopLater(slow);
        if (!here) offers?.movingTo(null);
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

    function toggleSeparateMode(wantSeparate) {
      const cur = getSettings();
      const wasSeparate = isSeparate(cur);
      const nextSeparate = wantSeparate === undefined ? !wasSeparate : Boolean(wantSeparate);
      if (nextSeparate && remote.targetId()) {
        const prevName = deviceName(remote.targetId());
        remote.release();
        toast(`Playing separately here. Stopped controlling ${prevName}`, 'info', DEVICE_NOTE);
      }
      const before = syncedCount;
      setSettings({ ...cur, pauseWhenElsewhere: !nextSeparate });
      if (syncedCount === before) {
        syncButtons();
        syncSettings();
        renderPopover();
      }
    }

    function act(name, deviceId) {
      if (name === 'turnOn') {
        const before = syncedCount;
        setSettings({ ...getSettings(), enabled: true });
        if (syncedCount === before) {
          syncButtons();
          syncSettings();
          renderPopover();
        }
        return;
      }
      if (name === 'toggleSeparate') {
        toggleSeparateMode();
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
        return;
      }
      if (name === 'resumeEarlier') {
        const place = (offers?.earlier() || []).find(p => p.baseDeviceId === deviceId);
        close();
        if (!place) return;
        unlockAudio?.();
        offers.takeEarlier(place);
      }
    }

    function onPopoverClick(ev) {
      const btn = ev.target.closest?.('[data-connect-act]');
      if (!btn) return;
      ev.preventDefault();
      ev.stopPropagation();
      act(btn.dataset.connectAct, btn.dataset.device || '');
    }

    function onPopoverKey(ev) {
      if (ev.key === 'Tab') {
        close({ restoreFocus: false });
        return;
      }
      if ((ev.key === ' ' || ev.code === 'Space') && ev.target === $('connect-popover')) {
        ev.preventDefault();
        return;
      }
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
      if (pop.contains(ev.target) || ev.composedPath?.().includes(pop)) return;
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
      syncedCount += 1;
      announce();
      syncButtons();
      syncBanner();
      syncQueueTitle();
      syncTick();
      syncUnlatch();
      syncSettings();
      renderPopover();
    }

    function remoteChanged(info = {}) {
      offers?.setControlling(Boolean(remote.targetId()));
      const onStrip = Boolean(info.lost && offers && info.change);
      if (onStrip) {
        offers.lost(info.change);
        root.OctoConnect?.timingLine?.('lost', connect.serverNow?.() ?? now(), info.change.trackId || '', info.change.positionMs ?? 0);
      }
      if (info.lost && (!onStrip || !stripVisible())) {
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
      const separate = isSeparate(settings);
      const custom = identity.customName;
      return `
        <div class="settings-group" id="connect-settings">
          <div class="settings-group-title">Devices</div>
          <div class="settings-card">
            <div class="settings-row">
              <div class="settings-label-wrap">
                <div class="settings-label" id="connect-set-enabled-label">Remote control</div>
                <div class="settings-note" id="connect-set-enabled-note">Control playback across your devices signed into this server.</div>
              </div>
              <label class="switch"><input type="checkbox" data-connect-set="enabled" aria-labelledby="connect-set-enabled-label" aria-describedby="connect-set-enabled-note"${settings.enabled ? ' checked' : ''} /><span class="switch-track"></span></label>
            </div>
            <div class="settings-row settings-row-nested"${settings.enabled ? '' : ' hidden'}>
              <div class="settings-label-wrap">
                <div class="settings-label" id="connect-set-separate-label">${esc(words('connect.play_separately'))}</div>
                <div class="settings-note" id="connect-set-separate-note">${esc(words('connect.play_separately_note'))}</div>
              </div>
              <label class="switch"><input type="checkbox" data-connect-set="playSeparately" aria-labelledby="connect-set-separate-label" aria-describedby="connect-set-separate-note"${separate ? ' checked' : ''} /><span class="switch-track"></span></label>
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

    function syncSettings() {
      const group = $('connect-settings');
      if (!group) return;
      const settings = getSettings();
      const enabled = group.querySelector?.('[data-connect-set="enabled"]');
      if (enabled) enabled.checked = Boolean(settings.enabled);
      const separate = group.querySelector?.('[data-connect-set="playSeparately"]');
      if (separate) separate.checked = isSeparate(settings);
      group.querySelectorAll?.('.settings-row-nested').forEach(row => { row.hidden = !settings.enabled; });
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
          if (key === 'playSeparately') {
            toggleSeparateMode(Boolean(input.checked));
            return;
          }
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
      $('connect-offer')?.addEventListener('click', onOfferClick);
      if (typeof root.ResizeObserver === 'function') {
        const watch = new root.ResizeObserver(() => measureStrips());
        for (const id of ['connect-banner', 'connect-autoplay']) {
          const el = $(id);
          if (el) watch.observe(el);
        }
      }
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
      tapOffer,
      offerTakesBarPlay,
      measureStrips,
    };
  }

  root.OctoConnectUi = {
    IDLE_UNLATCH_MS,
    AWAY_UNLATCH_MS,
    OFFER_RULES,
    WORDS,
    words,
    placeText,
    ageText,
    placeKey,
    savedKey,
    offerNoticeKey,
    fnv1a,
    savedQueueStandsAlone,
    deriveOffer,
    earlierPlaces,
    samePlaces,
    createOfferStore,
    createOffers,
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
