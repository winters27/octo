// Octo Built-in Web Player SPA controller.
// Pure OpenSubsonic client UI: Home, Albums, Album Detail, Artists, Artist Detail,
// Playlists, Favorites, Genres & Radio, Instant Search, Queue Drawer, and Immersive Now Playing.
(function (root) {
  'use strict';

  const ALBUMS_PAGE_SIZE = 60;
  const SONGS_PAGE_SIZE = 500;
  const SONGS_MAX_CATALOG = 50000;
  const SONGS_RENDER_STEP = 150;
  const SONGS_QUEUE_CAP = 1000;
  const CACHE_TTL = Object.freeze({
    home: 45000,
    songs: 180000,
    albums: 60000,
    artists: 120000,
    playlists: 60000,
    favorites: 60000,
  });
  const LIVE_STATE_KEY = 'octo.player.liveState.v1';
  const LIVE_CHANNEL_NAME = 'octo-live-playback';
  const DEFAULT_FAVICON_URL = '/Assets/octo_logo.png';
  const SETTINGS_TABS = ['playback', 'eq', 'appearance', 'lyrics', 'apps', 'scrobbling', 'shortcuts'];
  const OCTO_APP_URLS = Object.freeze({
    releases: 'https://github.com/winters27/octo-player/releases/latest',
    iphone: 'https://octoplayer.app/testflight/',
    fdroid: 'https://winters27.github.io/octo/fdroid/',
    source: 'https://github.com/winters27/octo-player',
  });

  function publishLiveState(state, storage, channel) {
    try {
      if (storage) {
        if (state) storage.setItem(LIVE_STATE_KEY, JSON.stringify(state));
        else storage.removeItem(LIVE_STATE_KEY);
      }
    } catch {}
    try {
      if (channel && typeof channel.postMessage === 'function') {
        channel.postMessage({ type: 'liveState', state: state || null });
      }
    } catch {}
  }

  function updateDynamicFavicon(doc, coverUrl, stateRef) {
    const state = stateRef || { lastUrl: null, seq: 0 };
    const nextUrl = String(coverUrl || '').trim();
    if (nextUrl === state.lastUrl) return false;
    state.lastUrl = nextUrl;
    const seq = ++state.seq;
    const link = doc?.querySelector?.('link[rel="icon"]');
    if (!link) return false;
    if (!nextUrl) {
      link.href = DEFAULT_FAVICON_URL;
      return true;
    }
    const ImgCtor = typeof Image === 'function' ? Image : doc?.defaultView?.Image;
    if (typeof ImgCtor !== 'function') {
      link.href = DEFAULT_FAVICON_URL;
      return false;
    }
    const img = new ImgCtor();
    img.crossOrigin = 'anonymous';
    img.onload = () => {
      if (seq !== state.seq) return;
      try {
        const size = 64;
        const radius = 14;
        const canvas = doc.createElement('canvas');
        canvas.width = size;
        canvas.height = size;
        const ctx = canvas.getContext('2d');
        if (!ctx) {
          link.href = DEFAULT_FAVICON_URL;
          return;
        }
        ctx.beginPath();
        ctx.moveTo(radius, 0);
        ctx.lineTo(size - radius, 0);
        ctx.quadraticCurveTo(size, 0, size, radius);
        ctx.lineTo(size, size - radius);
        ctx.quadraticCurveTo(size, size, size - radius, size);
        ctx.lineTo(radius, size);
        ctx.quadraticCurveTo(0, size, 0, size - radius);
        ctx.lineTo(0, radius);
        ctx.quadraticCurveTo(0, 0, radius, 0);
        ctx.closePath();
        ctx.clip();
        const iw = img.naturalWidth || img.width || size;
        const ih = img.naturalHeight || img.height || size;
        const side = Math.min(iw, ih);
        const sx = Math.max(0, (iw - side) / 2);
        const sy = Math.max(0, (ih - side) / 2);
        ctx.drawImage(img, sx, sy, side, side, 0, 0, size, size);
        link.href = canvas.toDataURL('image/png');
      } catch {
        link.href = DEFAULT_FAVICON_URL;
      }
    };
    img.onerror = () => {
      if (seq !== state.seq) return;
      link.href = DEFAULT_FAVICON_URL;
    };
    img.src = nextUrl;
    return true;
  }

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function fmtTime(sec) {
    const s = Math.max(0, Math.floor(Number(sec) || 0));
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const rem = s % 60;
    if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${String(rem).padStart(2, '0')}`;
    return `${m}:${String(rem).padStart(2, '0')}`;
  }

  function fmtTotalDuration(sec) {
    const s = Math.max(0, Math.floor(Number(sec) || 0));
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    if (h > 0) return `${h} hr ${m} min`;
    return `${Math.max(1, m)} min`;
  }

  function fmtCompactDuration(sec) {
    const total = Math.max(0, Math.floor(Number(sec) || 0));
    if (total <= 0) return '';
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    if (h > 0) return `${h}h ${String(m).padStart(2, '0')}m`;
    return `${Math.max(1, m)}m`;
  }

  function parseCreatedTimestamp(val) {
    if (typeof val === 'number' && Number.isFinite(val)) return val;
    if (!val) return NaN;
    const normalized = String(val).trim().replace(/(\.\d{3})\d+/, '$1');
    const ms = Date.parse(normalized);
    return Number.isFinite(ms) ? ms : NaN;
  }

  function sortClassicSongs(list, sortKey = 'default', dir = 'asc') {
    if (!Array.isArray(list)) return [];
    if (!sortKey || sortKey === 'default') return list.slice();
    const mul = dir === 'desc' ? -1 : 1;
    const cmpText = (a, b) => String(a || '').localeCompare(String(b || ''), undefined, { sensitivity: 'base', numeric: true });
    const cmpStrField = (a, b) => {
      const sa = String(a || '').trim();
      const sb = String(b || '').trim();
      if (!sa && !sb) return 0;
      if (!sa) return 1;
      if (!sb) return -1;
      return cmpText(sa, sb) * mul;
    };
    const cmpPosNum = (a, b) => {
      const na = Number(a);
      const nb = Number(b);
      const validA = Number.isFinite(na) && na > 0;
      const validB = Number.isFinite(nb) && nb > 0;
      if (!validA && !validB) return 0;
      if (!validA) return 1;
      if (!validB) return -1;
      if (na === nb) return 0;
      return (na < nb ? -1 : 1) * mul;
    };
    return list.slice().sort((a, b) => {
      let c = 0;
      if (sortKey === 'title') {
        c = cmpStrField(a.title, b.title);
        if (c === 0) c = cmpText(a.artist, b.artist);
      } else if (sortKey === 'artist') {
        c = cmpStrField(a.artist, b.artist);
        if (c === 0) c = cmpText(a.album, b.album);
        if (c === 0) c = (Number(a.discNumber) || 1) - (Number(b.discNumber) || 1);
        if (c === 0) c = (Number(a.track) || 0) - (Number(b.track) || 0);
        if (c === 0) c = cmpText(a.title, b.title);
      } else if (sortKey === 'album') {
        c = cmpStrField(a.album, b.album);
        if (c === 0) c = (Number(a.discNumber) || 1) - (Number(b.discNumber) || 1);
        if (c === 0) c = (Number(a.track) || 0) - (Number(b.track) || 0);
        if (c === 0) c = cmpText(a.title, b.title);
      } else if (sortKey === 'created') {
        c = cmpPosNum(parseCreatedTimestamp(a.created), parseCreatedTimestamp(b.created));
        if (c === 0) c = cmpText(a.album, b.album);
        if (c === 0) c = (Number(a.discNumber) || 1) - (Number(b.discNumber) || 1);
        if (c === 0) c = (Number(a.track) || 0) - (Number(b.track) || 0);
        if (c === 0) c = cmpText(a.title, b.title);
      } else if (sortKey === 'playCount') {
        c = cmpPosNum(a.playCount, b.playCount);
        if (c === 0) c = cmpText(a.title, b.title);
      } else if (sortKey === 'rating') {
        c = cmpPosNum(a.userRating, b.userRating);
        if (c === 0) c = cmpText(a.title, b.title);
      } else if (sortKey === 'year') {
        c = cmpPosNum(a.year, b.year);
        if (c === 0) c = cmpText(a.album, b.album);
        if (c === 0) c = cmpText(a.title, b.title);
      } else if (sortKey === 'duration') {
        c = cmpPosNum(a.duration, b.duration);
        if (c === 0) c = cmpText(a.title, b.title);
      }
      return c;
    });
  }

  function sortClassicArtists(list, sortKey = 'az') {
    if (!Array.isArray(list)) return [];
    const cmpText = (a, b) => String(a || '').localeCompare(String(b || ''), undefined, { sensitivity: 'base', numeric: true });
    const base = sortKey === 'starred' ? list.filter(a => Boolean(a.starred)) : list.slice();
    if (sortKey === 'za') return base.sort((a, b) => cmpText(b.name, a.name));
    if (sortKey === 'albums') {
      return base.sort((a, b) => {
        const diff = (Number(b.albumCount) || 0) - (Number(a.albumCount) || 0);
        return diff !== 0 ? diff : cmpText(a.name, b.name);
      });
    }
    return base.sort((a, b) => cmpText(a.name, b.name));
  }

  const LOSSLESS_SUFFIXES = new Set(['flac', 'alac', 'wav', 'aiff', 'aif', 'dsd', 'dsf', 'dff', 'ape', 'wv', 'pcm']);

  function isLosslessSong(song) {
    if (!song) return false;
    const suffix = String(song.suffix || '').trim().toLowerCase();
    if (suffix && LOSSLESS_SUFFIXES.has(suffix)) return true;
    const mime = String(song.contentType || '').toLowerCase();
    return Boolean(mime && (mime.includes('flac') || mime.includes('wav') || mime.includes('aiff') || mime.includes('alac') || mime.includes('dsd')));
  }

  function extractSongFilterFacets(songs) {
    const genreSet = new Set();
    const decadeSet = new Set();
    for (const s of songs || []) {
      const g = String(s?.genre || '').trim();
      if (g) genreSet.add(g);
      const y = Number(s?.year) || 0;
      if (y >= 1900 && y <= 2100) decadeSet.add(Math.floor(y / 10) * 10);
    }
    const genres = Array.from(genreSet).sort((a, b) => a.localeCompare(b, undefined, { sensitivity: 'base', numeric: true }));
    const decades = Array.from(decadeSet).sort((a, b) => b - a);
    return { genres, decades };
  }

  function applySongFilterRules(songs, query = {}, nowMs = Date.now()) {
    if (!Array.isArray(songs)) return [];
    const term = String(query?.text || '').trim().toLowerCase();
    const rules = query?.rules || {};
    const addedDays = rules.added === 'week' ? 7 : (rules.added === 'month' ? 30 : (rules.added === 'year' ? 365 : 0));
    const addedCutoff = addedDays > 0 ? nowMs - addedDays * 86400000 : null;
    const minRating = Number(rules.rating) || 0;
    const wantGenre = String(rules.genre || '').trim();
    const wantDecade = Number(rules.decade) || 0;
    const hasRule = Boolean(
      term
      || addedCutoff !== null
      || rules.played === 'never'
      || rules.favorites
      || rules.lossless
      || minRating > 0
      || wantGenre
      || wantDecade > 0,
    );
    if (!hasRule) return songs;
    return songs.filter(song => {
      if (rules.favorites && !song.starred) return false;
      if (rules.lossless && !isLosslessSong(song)) return false;
      if (rules.played === 'never' && Number(song.playCount) > 0) return false;
      if (minRating > 0 && (Number(song.userRating) || 0) < minRating) return false;
      if (wantGenre && String(song.genre || '').trim() !== wantGenre) return false;
      if (wantDecade > 0) {
        const y = Number(song.year) || 0;
        if (y < wantDecade || y >= wantDecade + 10) return false;
      }
      if (addedCutoff !== null) {
        const ts = parseCreatedTimestamp(song.created);
        if (Number.isNaN(ts) || ts < addedCutoff) return false;
      }
      if (term) {
        const hay = `${song.title || ''} ${song.artist || ''} ${song.album || ''} ${song.genre || ''} ${song.year || ''}`.toLowerCase();
        if (!hay.includes(term)) return false;
      }
      return true;
    });
  }

  function describeSongFilterRules(rules = {}) {
    const pills = [];
    if (rules.added === 'week') pills.push({ key: 'added', label: 'Added in the last week' });
    else if (rules.added === 'month') pills.push({ key: 'added', label: 'Added in the last month' });
    else if (rules.added === 'year') pills.push({ key: 'added', label: 'Added in the last year' });
    if (rules.played === 'never') pills.push({ key: 'played', label: 'Never played' });
    if (rules.favorites) pills.push({ key: 'favorites', label: 'Favorites' });
    if (rules.lossless) pills.push({ key: 'lossless', label: 'Lossless' });
    const rating = Number(rules.rating) || 0;
    if (rating >= 1 && rating <= 5) {
      pills.push({ key: 'rating', label: rating === 5 ? '5 stars' : `${rating}+ stars` });
    }
    if (rules.genre) pills.push({ key: 'genre', label: String(rules.genre) });
    if (Number(rules.decade) > 0) pills.push({ key: 'decade', label: `${Number(rules.decade)}s` });
    return pills;
  }

  /**
   * Where a link to the server dashboard's `path` goes. With no port of its own (`port` null)
   * the dashboard shares this page's address, so the link stays the path. With one it names the
   * host this page was opened on at that port, over the plain web address the dashboard's own
   * listener serves.
   */
  function dashboardHref(port, hostname, path = '/admin') {
    const scheme = 'http:';
    const where = String(path || '/admin');
    const own = Number(port);
    const host = String(hostname || '').trim();
    if (!where.startsWith('/') || !Number.isInteger(own) || own < 1 || own > 65535) return where;
    if (!host || /[\s/\\@?#]/.test(host)) return where;
    return `${scheme}//${host}:${own}${where}`;
  }

  function greetingForHour(hour) {
    if (hour < 5) return 'Late night listening';
    if (hour < 12) return 'Good morning';
    if (hour < 18) return 'Good afternoon';
    return 'Good evening';
  }

  function formatCodecBadge(track, streamSpec = null) {
    if (!track) return '';
    if (streamSpec && streamSpec.isTranscoded) {
      const src = track.suffix ? String(track.suffix).toUpperCase() : '';
      const dst = streamSpec.label || (streamSpec.format ? String(streamSpec.format).toUpperCase() : 'Transcoded');
      return src ? `${src} → ${dst}` : `${dst} (Transcoded)`;
    }
    const parts = [];
    if (track.suffix) parts.push(String(track.suffix).toUpperCase());
    if (track.bitDepth && track.samplingRate) {
      parts.push(`${track.bitDepth}-bit / ${(track.samplingRate / 1000).toFixed(1).replace(/\.0$/, '')} kHz`);
    }
    if (track.bitRate) parts.push(`${track.bitRate} kbps`);
    return parts.join(' · ');
  }

  function initials(name) {
    const raw = String(name || '?').trim();
    const words = raw.split(/\s+/).filter(w => /[A-Za-z0-9]/.test(w));
    if (words.length >= 2) return `${words[0][0]}${words[1][0]}`.toUpperCase();
    if (words.length === 1) return words[0].slice(0, 2).toUpperCase();
    return (raw || '?').slice(0, 2).toUpperCase();
  }

  function isSubsonicAuthError(err) {
    const code = Number(err?.code || 0);
    return code === 40 || code === 41 || code === 42 || code === 44;
  }

  // What the sign-in says went wrong: the server's own words, or plain ones when nothing that
  // reads like Octo answered.
  function signInWords(err) {
    const words = String(err?.message || '');
    const unanswered = err?.name === 'TypeError' || /^(Server returned HTTP|Unexpected response)/.test(words);
    if (unanswered) return 'Octo didn’t answer. Check your connection and try again.';
    return words || 'Couldn’t sign in. Try again in a moment.';
  }

  function hasRadioDiscoveryExtension(extensions) {
    if (!Array.isArray(extensions)) return false;
    return extensions.some(ext => {
      const name = typeof ext === 'string' ? ext : ext?.name;
      return name === 'octoRadioDiscovery' || name === 'octoRadioSources';
    });
  }

  const SONG_FIX_POLL_MS = 1200;
  const SONG_FIX_MAX_POLL_MS = 300000;
  const SONG_FIX_ACTIVE_STATES = new Set([
    'queued',
    'searching',
    'downloading',
    'checking',
    'verifying',
    'replacing',
    'importing',
    'running',
    'pending',
    'started',
    'restoring',
  ]);

  const SONG_FIX_WORDS = Object.freeze({
    menuFix: 'Fix this song',
    menuDetails: 'Song details',
    menuPlayNext: 'Play next',
    menuAddQueue: 'Add to queue',
    menuAddPlaylist: 'Add to playlist',
    menuShare: 'Share link',
    menuStartRadio: 'Start radio',
    menuDiscoveryRadio: 'Discovery radio',
    menuGoAlbum: 'Go to album',
    menuGoArtist: 'Go to artist',
    menuFavorite: 'Favorite',
    menuQueueRemove: 'Remove from queue',
    menuQueueUp: 'Move up',
    menuQueueDown: 'Move down',
    menuUnfavorite: 'Remove from favorites',
    menuAddLibrary: 'Add to library',
    modalTitle: 'Fix this song',
    modalPrompt: 'What is wrong with this song?',
    detailsTitle: 'Song details',
    detailsFixButton: 'Fix this song',
    detailsCloseButton: 'Close',
    detailsUnknown: 'Unknown',
    detailsOriginLibrary: 'In your library',
    detailsOriginStream: 'Outside stream',
    detailsLabelTitle: 'Title',
    detailsLabelArtist: 'Artist',
    detailsLabelAlbum: 'Album',
    detailsLabelTrack: 'Track',
    detailsLabelYear: 'Year',
    detailsLabelGenre: 'Genre',
    detailsLabelLength: 'Length',
    detailsLabelFormat: 'Format',
    detailsLabelSource: 'Source',
    loadingOptions: 'Checking fix options...',
    offlineNotice: 'Connect to your Octo server to fix this song.',
    loadOptionsError: 'Could not load fix options for this song.',
    lostConnection: 'Lost connection to server. Checking again...',
    pollTimedOut: 'This is taking longer than expected. You can keep listening and check back shortly.',
    unsupportedReason: 'This server does not support song fixes yet.',
    noPermissionFallback: 'You do not have permission to change files for this song.',
    retryButton: 'Try again',
    cancelButton: 'Cancel',
    doneButton: 'Done',
    backButton: 'Back',
    putBackTitle: 'Put back previous copy',
    putBackAction: 'Put back',
    putBackWorking: 'Putting back previous copy...',
    putBackToast: 'Put back previous copy.',
    putBackFallbackSummary: 'A previous copy of this song can be restored.',
    issueInstrumentalTitle: 'Instrumental or no vocals',
    issueInstrumentalSub: 'Plays a backing beat or karaoke track instead of the vocals.',
    issueWrongVersionTitle: 'Wrong version',
    issueWrongVersionSub: 'Clean edit, live take, remix, sped-up copy, or a different song.',
    issueQualityTitle: 'Glitchy, cut off, or low quality',
    issueQualitySub: 'Skips, cuts off early, distorts, or sounds rough.',
    issueMetadataTitle: 'Wrong tags, cover art, or lyrics',
    issueMetadataSub: 'Audio is right, but the title, artwork, or synced lyrics need fixing.',
    mismatchPrompt: 'Which kind of mismatch?',
    mismatchClean: 'Clean instead of explicit',
    mismatchLive: 'Live or acoustic',
    mismatchRemix: 'Remix or sped up',
    mismatchDifferent: 'Different song',
    findAndReplace: 'Find and replace',
    pickManually: 'Pick a copy yourself',
    startingFix: 'Starting fix...',
    queuedStage: 'Queued for replacement...',
    downloadingStage: 'Downloading replacement copy...',
    searchingStage: 'Looking for a better copy...',
    checkingStage: 'Checking candidate copy...',
    replacingStage: 'Updating your library...',
    candidateCounterPrefix: 'Checking copy ',
    candidateCounterJoin: ' of ',
    fixedHeadline: 'Song updated',
    fixedDetail: 'Your library copy has been updated.',
    notFoundHeadline: 'No matching replacement found',
    notFoundDetail: 'Your original file was left untouched. You can pick a copy yourself instead.',
    failedHeadline: 'Could not fix this song',
    failedDetail: 'Your original file was left untouched.',
    undoAction: 'Undo',
    replacedToastPrefix: 'Replaced ',
    requestHeading: 'Request a fix from the library owner',
    requestSub: 'This song is in the shared library. Send a quick note so the owner can review and replace it.',
    requestNoteLabel: 'Optional note',
    requestNotePlaceholder: 'Describe what sounded wrong (optional)',
    requestSubmit: 'Send fix request',
    requestSending: 'Sending fix request...',
    requestSentHeadline: 'Fix request sent',
    requestSentDetail: 'The library owner will review this song and replace it.',
    requestSentToast: 'Fix request sent to the library owner.',
    metaChooseLyrics: 'Choose synced lyrics',
    metaLookupTags: 'Look up tags',
    metaFixCover: 'Fix cover art',
    metaOpenManage: 'Open in Manage',
    metaLookingUpTags: 'Looking up tags...',
    metaTagsFound: 'Tag lookup complete.',
    metaTagsNoMatch: 'No tag changes suggested.',
    metaTagsSuggestHeading: 'Suggested tag updates',
    metaTagsApplyButton: 'Apply suggested tags',
    metaTagsApplying: 'Applying tags...',
    metaTagsApplied: 'Tags updated.',
    metaTagsQueued: 'Tag update queued.',
    metaTagsApplyFailed: 'Could not update tags.',
    metaTagsUndone: 'Tag changes undone.',
    metaTagsUndoFailed: 'Could not undo tag changes.',
    metaFixingCover: 'Updating cover art...',
    metaCoverUpdated: 'Cover art updated.',
    metaCoverQueued: 'Cover art update queued.',
    metaCoverFailed: 'Could not update cover art.',
    metaLookupFailed: 'Could not look up tags right now.',
    lyricsHeading: 'Choose synced lyrics',
    lyricsLoading: 'Looking for lyrics...',
    lyricsEmpty: 'No alternate lyrics were found for this song.',
    lyricsAuto: 'Use Octo automatic lyrics',
    lyricsHide: 'Hide lyrics for this song',
    lyricsWordSyncedTag: 'Word-synced',
    lyricsSyncedTag: 'Synced',
    lyricsPlainTag: 'Plain',
    lyricsInstrumentalTag: 'Instrumental',
    lyricsAppliedToast: 'Lyrics choice saved.',
    lyricsApplyError: 'Could not save lyrics choice.',
    manualHeading: 'Pick a copy yourself',
    manualSearching: 'Searching sources for copies...',
    manualEmpty: 'No copies found yet.',
    manualPickButton: 'Use this copy',
    manualReadyButton: 'Replace copy',
    manualConfirmButton: 'Replace anyway',
    manualQueuedToast: 'Replacement started.',
    manualError: 'Could not load matching copies.',
    streamHeading: 'Choose a stream version',
    streamSub: 'Pick which recording plays for this song.',
    streamLoading: 'Loading available versions...',
    streamEmpty: 'No other stream versions were found for this song.',
    streamCurrentBadge: 'Playing now',
    streamResetPick: 'Go back to Octo\'s pick',
    streamWrongLyrics: 'Wrong lyrics?',
    streamUpdatedToast: 'Stream version updated.',
    streamError: 'Could not load stream versions.',
    streamPickError: 'Could not switch stream version.',
  });

  function hasOpenSubsonicExtension(extensions, name, minVersion = 1) {
    if (!Array.isArray(extensions) || !name) return false;
    return extensions.some(ext => {
      if (typeof ext === 'string') return ext === name;
      if (!ext || ext.name !== name) return false;
      if (!Array.isArray(ext.versions) || ext.versions.length === 0) return minVersion <= 1;
      return ext.versions.some(v => Number(v) >= minVersion);
    });
  }

  function isLocalOrRadioSong(song, isRadio = false) {
    if (isRadio || !song || !song.id) return true;
    const id = String(song.id).trim();
    if (!id) return true;
    if (song.isLocal === true || song.localOnly === true || song.isRadio === true) return true;
    return /^(local|file|radio):/i.test(id);
  }

  function canOfferSongFix(song, { supportsSongFix = false, supportsStreamVersions = false, isRadio = false } = {}) {
    if (isLocalOrRadioSong(song, isRadio)) return false;
    if (!supportsSongFix && !supportsStreamVersions) return false;
    if (supportsSongFix) return true;
    return isExternalItem(song);
  }

  function collectCoverAliasIds(song) {
    if (!song || typeof song !== 'object') return [];
    const id = String(song.id || '').trim();
    const coverArt = String(song.coverArt || '').trim();
    const albumId = String(song.albumId || '').trim();
    const raw = [
      id,
      id && !id.startsWith('mf-') ? `mf-${id}` : '',
      coverArt,
      albumId,
      albumId && !albumId.startsWith('al-') ? `al-${albumId}` : '',
    ].filter(Boolean);
    return Array.from(new Set(raw));
  }

  function isActiveFixState(state) {
    return SONG_FIX_ACTIVE_STATES.has(String(state || '').trim().toLowerCase());
  }

  function classifyFixSongState(state) {
    const st = String(state || '').trim().toLowerCase();
    if (st === 'done') return 'done';
    if (st === 'requested') return 'requested';
    if (st === 'notfound') return 'notFound';
    if (st === 'failed' || st === 'error' || st === 'cancelled' || st === 'skipped') return 'failed';
    if (isActiveFixState(st)) return 'active';
    return 'failed';
  }

  const SONG_FIX_TAG_FIELDS = Object.freeze([
    ['title', 'Title'],
    ['artist', 'Artist'],
    ['album', 'Album'],
    ['albumArtist', 'Album artist'],
    ['year', 'Year'],
    ['genre', 'Genre'],
    ['track', 'Track'],
    ['disc', 'Disc'],
    ['isrc', 'ISRC'],
  ]);

  function diffSuggestedTags(current, suggested) {
    if (!suggested || typeof suggested !== 'object') return [];
    const cur = current && typeof current === 'object' ? current : {};
    const diffs = [];
    for (const [key, label] of SONG_FIX_TAG_FIELDS) {
      if (!Object.prototype.hasOwnProperty.call(suggested, key)) continue;
      const rawNext = suggested[key];
      if (rawNext === null || rawNext === undefined) continue;
      const nextVal = String(rawNext).trim();
      if (!nextVal) continue;
      const rawPrev = cur[key];
      const prevVal = rawPrev === null || rawPrev === undefined ? '' : String(rawPrev).trim();
      if (nextVal !== prevVal) {
        diffs.push({ key, label, from: prevVal, to: nextVal });
      }
    }
    return diffs;
  }

  function canShowOpenInManage(options, supportsManage) {
    if (!supportsManage) return false;
    if (!options || options.canOpenManage !== true) return false;
    if (options.metadataPaths && options.metadataPaths.canOpenManage === false) return false;
    return true;
  }

  function computeTrackMenuPosition(anchorRect, menuSize, viewport) {
    const winW = Math.max(320, Number(viewport?.width) || 1280);
    const winH = Math.max(320, Number(viewport?.height) || 800);
    const pad = 12;
    const rawW = Number(menuSize?.width) || 256;
    const menuW = Math.min(284, Math.max(220, Math.min(rawW, winW - pad * 2)));
    const menuH = Math.max(80, Number(menuSize?.height) || 260);
    const leftAnchor = typeof anchorRect?.right === 'number'
      ? Math.round(anchorRect.right - menuW)
      : Math.round(Number(anchorRect?.x ?? anchorRect?.left ?? pad));
    const maxLeft = Math.max(pad, winW - menuW - pad);
    const left = Math.max(pad, Math.min(leftAnchor, maxLeft));
    const bottomY = typeof anchorRect?.bottom === 'number'
      ? Math.round(anchorRect.bottom + 8)
      : Math.round(Number(anchorRect?.y ?? pad));
    const topEdge = typeof anchorRect?.top === 'number'
      ? anchorRect.top
      : Number(anchorRect?.y ?? pad);
    const fitsBelow = (bottomY + menuH) <= (winH - pad);
    const aboveTop = Math.round(topEdge - menuH - 8);
    const flippedUp = !fitsBelow && aboveTop >= pad;
    const maxTop = Math.max(pad, winH - menuH - pad);
    const top = flippedUp ? aboveTop : Math.max(pad, Math.min(bottomY, maxTop));
    const originX = leftAnchor > maxLeft ? 'right' : 'left';
    const originY = flippedUp ? 'bottom' : 'top';
    return {
      left,
      top,
      width: menuW,
      flippedUp,
      transformOrigin: `${originX} ${originY}`,
    };
  }

  const MAX_ACQ_ENTRIES = 500;
  const ACQ_POLL_MS = 2000;
  const ACQ_MISSING_GRACE_MS = 12000;
  const ACQ_MAX_CONSECUTIVE_ERRORS = 5;
  const ACQ_MAX_BACKOFF_MS = 30000;
  const ACQ_STATE_TO_PHASE = Object.freeze({
    queued: 'waiting',
    searching: 'searching',
    downloading: 'downloading',
    verifying: 'checking',
    importing: 'adding',
    done: 'done',
    failed: 'failed',
  });
  const IN_FLIGHT_PHASES = new Set(['waiting', 'searching', 'downloading', 'checking', 'adding']);
  const ADD_PHASE_CLASSES = ['is-waiting', 'is-searching', 'is-downloading', 'is-checking', 'is-adding', 'is-done', 'is-failed', 'is-busy'];

  function isInFlightPhase(phase) {
    return IN_FLIGHT_PHASES.has(phase);
  }

  function isExternalItem(item, landed = null) {
    if (!item) return false;
    const id = String(item.id || '');
    if (landed && id && typeof landed.has === 'function' && landed.has(id)) return false;
    return Boolean(item.isExternal === true || /^ext-/i.test(id));
  }

  function mapAcquisitionRow(row) {
    if (!row || typeof row !== 'object') return null;
    const rawState = String(row.state || '').trim().toLowerCase();
    const phase = ACQ_STATE_TO_PHASE[rawState];
    if (!phase) return null;
    const rawProgress = row.progress;
    const hasProgress = rawProgress !== null && rawProgress !== undefined && rawProgress !== '' && Number.isFinite(Number(rawProgress));
    const num = hasProgress ? Number(rawProgress) : null;
    const scaled = num === null ? null : (num <= 1 ? Math.round(num * 10000) / 100 : num);
    const progress = scaled === null ? null : Math.max(0, Math.min(100, scaled));
    return {
      phase,
      progress,
      error: row.error ? String(row.error).trim() : '',
      libraryId: row.libraryId ? String(row.libraryId) : '',
      kind: row.kind ? String(row.kind).trim().toLowerCase() : '',
      album: row.album ? String(row.album) : '',
      artist: row.artist ? String(row.artist) : '',
    };
  }

  function phaseLabel(entry) {
    const phase = typeof entry === 'string' ? entry : (entry?.phase || 'none');
    if (phase === 'waiting') return 'Waiting its turn';
    if (phase === 'searching') return 'Searching for a source';
    if (phase === 'downloading') {
      const p = entry && typeof entry === 'object' ? entry.progress : null;
      if (p !== null && p !== undefined && p !== '' && Number.isFinite(Number(p))) {
        const clamped = Math.max(0, Math.min(100, Math.round(Number(p))));
        return `Downloading ${clamped}%`;
      }
      return 'Downloading';
    }
    if (phase === 'checking') return 'Checking it is the right song';
    if (phase === 'adding') return 'Adding to your library';
    if (phase === 'done') return 'In your library';
    if (phase === 'failed') {
      const err = entry && typeof entry === 'object' && entry.error ? String(entry.error).trim() : '';
      return err ? `Could not add it: ${err}. Click to try again.` : 'Could not add it. Click to try again.';
    }
    return 'Add to library';
  }

  function normalizeMatchText(s) {
    return String(s || '').trim().toLowerCase().replace(/\s+/g, ' ');
  }

  function sameAlbumKey(rowAlbum, rowArtist, meta) {
    if (!meta) return false;
    const a = normalizeMatchText(rowAlbum);
    const mName = normalizeMatchText(meta.name);
    if (!a || !mName || a !== mName) return false;
    const rArt = normalizeMatchText(rowArtist);
    const mArt = normalizeMatchText(meta.artist);
    if (!rArt || !mArt) return true;
    return rArt === mArt;
  }

  function aggregateAlbumEntries(entries, expectedCount = 0) {
    if (!Array.isArray(entries) || !entries.length) return null;
    const valid = entries.filter(Boolean);
    if (!valid.length) return null;
    const sample = valid.find(e => e.album || e.artist) || valid[0];
    const album = sample.album || '';
    const artist = sample.artist || '';
    const inFlight = valid.filter(e => isInFlightPhase(e.phase));
    if (inFlight.length > 0) {
      let phase = 'waiting';
      if (inFlight.some(e => e.phase === 'downloading')) phase = 'downloading';
      else if (inFlight.some(e => e.phase === 'adding')) phase = 'adding';
      else if (inFlight.some(e => e.phase === 'checking')) phase = 'checking';
      else if (inFlight.some(e => e.phase === 'searching')) phase = 'searching';
      let progress = null;
      if (phase === 'downloading') {
        const trackEntries = valid.filter(e => e.kind !== 'album');
        const pool = trackEntries.length > 0 ? trackEntries : valid;
        const hasNumeric = pool.some(e => e.phase === 'downloading' && e.progress !== null && e.progress !== undefined && Number.isFinite(Number(e.progress)));
        if (hasNumeric) {
          const denom = Math.max(pool.length, Number(expectedCount) || 0, 1);
          let sum = 0;
          for (const e of pool) {
            if (e.phase === 'done' || e.phase === 'checking' || e.phase === 'adding') {
              sum += 100;
            } else if (e.phase === 'downloading' && e.progress !== null && e.progress !== undefined && Number.isFinite(Number(e.progress))) {
              sum += Math.max(0, Math.min(100, Number(e.progress)));
            }
          }
          progress = Math.max(0, Math.min(100, sum / denom));
        }
      }
      return {
        phase,
        progress,
        error: '',
        libraryId: '',
        kind: 'album',
        album,
        artist,
      };
    }
    const minDone = Math.max(1, Number(expectedCount) || 0);
    if (valid.length >= minDone && valid.every(e => e.phase === 'done')) {
      const albumRow = valid.find(e => e.kind === 'album' && e.libraryId);
      return {
        phase: 'done',
        progress: 100,
        error: '',
        libraryId: albumRow ? String(albumRow.libraryId).trim() : '',
        kind: 'album',
        album,
        artist,
      };
    }
    const failed = valid.find(e => e.phase === 'failed');
    if (failed) {
      return {
        phase: 'failed',
        progress: null,
        error: failed.error || '',
        libraryId: '',
        kind: 'album',
        album,
        artist,
      };
    }
    return null;
  }

  function renderAddButtonInner(entry, size = 18) {
    const phase = typeof entry === 'string' ? entry : (entry?.phase || 'none');
    if (phase === 'done') {
      return '<svg class="ic" aria-hidden="true"><use href="#pi-check"/></svg>';
    }
    if (phase === 'failed') {
      return '<svg class="ic" aria-hidden="true"><use href="#pi-alert"/></svg>';
    }
    if (phase === 'downloading') {
      const p = entry && typeof entry === 'object' ? entry.progress : null;
      const hasNum = p !== null && p !== undefined && p !== '' && Number.isFinite(Number(p));
      if (hasNum) {
        const clamped = Math.max(0, Math.min(100, Number(p)));
        const offset = (100 - clamped).toFixed(1);
        return `<svg class="add-ring" viewBox="0 0 24 24" width="${size}" height="${size}" aria-hidden="true"><circle class="add-ring-track" cx="12" cy="12" r="9" pathLength="100"/><circle class="add-ring-fill" cx="12" cy="12" r="9" pathLength="100" style="stroke-dashoffset:${offset}"/></svg>`;
      }
      return `<svg class="add-ring is-indeterminate" viewBox="0 0 24 24" width="${size}" height="${size}" aria-hidden="true"><circle class="add-ring-track" cx="12" cy="12" r="9" pathLength="100"/><circle class="add-ring-fill" cx="12" cy="12" r="9" pathLength="100"/></svg>`;
    }
    if (isInFlightPhase(phase)) {
      return `<svg class="add-ring is-indeterminate" viewBox="0 0 24 24" width="${size}" height="${size}" aria-hidden="true"><circle class="add-ring-track" cx="12" cy="12" r="9" pathLength="100"/><circle class="add-ring-fill" cx="12" cy="12" r="9" pathLength="100"/></svg>`;
    }
    return '<svg class="ic" aria-hidden="true"><use href="#pi-plus"/></svg>';
  }

  function renderDetailAddAlbumContent(entry, defaultLabel = 'Add to library') {
    const phase = typeof entry === 'string' ? entry : (entry?.phase || 'none');
    const text = phase === 'none'
      ? defaultLabel
      : (phase === 'failed' ? 'Try again' : phaseLabel(entry));
    return `${renderAddButtonInner(entry, 16)}<span class="detail-add-label">${esc(text)}</span>`;
  }

  function applyAddPhaseClasses(el, phase) {
    if (!el || !el.classList) return;
    for (const cls of ADD_PHASE_CLASSES) el.classList.remove(cls);
    if (phase && phase !== 'none') {
      el.classList.add(`is-${phase}`);
      if (isInFlightPhase(phase)) el.classList.add('is-busy');
    }
  }

  // ── Artwork light ─────────────────────────────────────────────────────
  // A cover lends the page one hue of light. The hue is averaged in OKLab, weighted toward the
  // vivid pixels, then set to a fixed lightness and a capped chroma, so a dark or muddy cover
  // never browns the canvas. Warm hues sit lighter and quieter; a grey cover gives neutral light.
  // Colors come back as "r g b" so each use picks its own strength.
  const NEUTRAL_LIGHT = Object.freeze({ light: '196 204 208', glow: '150 160 166', tint: '226 230 232', ink: '28 31 33', washA: '68 78 86', washB: '48 58 66', neutral: true });

  function srgbToLinear(v) {
    const c = v / 255;
    return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
  }

  function linearToSrgb8(v) {
    const c = v <= 0.0031308 ? 12.92 * v : 1.055 * (v ** (1 / 2.4)) - 0.055;
    return Math.round(Math.min(1, Math.max(0, c)) * 255);
  }

  function rgbToOklab(r8, g8, b8) {
    const r = srgbToLinear(r8); const g = srgbToLinear(g8); const b = srgbToLinear(b8);
    const l = Math.cbrt(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
    const m = Math.cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
    const s = Math.cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
    return [
      0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
      1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
      0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    ];
  }

  function oklabToLinearRgb(L, a, b) {
    const l = (L + 0.3963377774 * a + 0.2158037573 * b) ** 3;
    const m = (L - 0.1055613458 * a - 0.0638541728 * b) ** 3;
    const s = (L - 0.0894841775 * a - 1.2914855480 * b) ** 3;
    return [
      4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
      -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
      -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ];
  }

  // Lightness and hue stay put; chroma steps down until the color fits sRGB
  function oklchToRgbString(L, C, h) {
    let c = C;
    for (let i = 0; i < 30; i += 1) {
      const rgb = oklabToLinearRgb(L, c * Math.cos(h), c * Math.sin(h));
      if (rgb.every(v => v >= -0.0005 && v <= 1.0005)) return rgb.map(linearToSrgb8).join(' ');
      c *= 0.88;
    }
    return oklabToLinearRgb(L, 0, 0).map(linearToSrgb8).join(' ');
  }

  function artLightFromPixels(data) {
    let wa = 0; let wb = 0; let wsum = 0;
    const samples = [];
    for (let i = 0; i + 3 < data.length; i += 4) {
      if (data[i + 3] < 128) continue;
      const [L, a, b] = rgbToOklab(data[i], data[i + 1], data[i + 2]);
      if (L < 0.12 || L > 0.97) continue;
      const pc = Math.hypot(a, b);
      const w = 0.02 + pc;
      wa += a * w; wb += b * w; wsum += w;
      if (pc >= 0.03) samples.push([a, b, pc]);
    }
    if (!wsum) return { ...NEUTRAL_LIGHT };
    const a = wa / wsum; const b = wb / wsum;
    const chroma = Math.hypot(a, b);
    if (chroma < 0.03) return { ...NEUTRAL_LIGHT };
    const h = Math.atan2(b, a);
    const hue = ((h * 180) / Math.PI + 360) % 360;
    const warm = hue >= 40 && hue <= 110;
    const C = Math.min(chroma, warm ? 0.06 : 0.085);
    let s2a = 0; let s2b = 0; let s2w = 0;
    for (const [pa, pb, pc] of samples) {
      const ph = Math.atan2(pb, pa);
      const dist = Math.abs(Math.sin((ph - h) / 2));
      const w2 = pc * (0.15 + dist * dist * 1.4);
      s2a += pa * w2; s2b += pb * w2; s2w += w2;
    }
    const h2 = s2w > 0 ? Math.atan2(s2b / s2w, s2a / s2w) : h + 0.45;
    const c2 = s2w > 0 ? Math.hypot(s2a / s2w, s2b / s2w) : chroma;
    const washC1 = Math.min(Math.max(chroma * 1.45, 0.085), warm ? 0.145 : 0.175);
    const washC2 = Math.min(Math.max(c2 * 1.35, 0.075), 0.165);
    return {
      light: oklchToRgbString(warm ? 0.72 : 0.66, C, h),
      glow: oklchToRgbString(0.58, C, h),
      tint: oklchToRgbString(0.9, C * 0.45, h),
      ink: oklchToRgbString(0.22, C * 0.6, h),
      washA: oklchToRgbString(warm ? 0.50 : 0.48, washC1, h),
      washB: oklchToRgbString(0.42, washC2, h2),
      neutral: false,
      hue: Math.round(hue),
    };
  }

  function sampleArtLight(doc, url, onLight, onError = null) {
    const ImgCtor = typeof Image === 'function' ? Image : doc?.defaultView?.Image;
    if (!url || typeof ImgCtor !== 'function') return;
    const img = new ImgCtor();
    img.crossOrigin = 'anonymous';
    img.onload = () => {
      try {
        const canvas = doc.createElement('canvas');
        canvas.width = 24;
        canvas.height = 24;
        const ctx = canvas.getContext('2d', { willReadFrequently: true });
        ctx.drawImage(img, 0, 0, 24, 24);
        const px = ctx.getImageData(0, 0, 24, 24).data;
        onLight(artLightFromPixels(px), px, img);
      } catch {
        if (typeof onError === 'function') onError();
      }
    };
    img.onerror = () => {
      if (typeof onError === 'function') onError();
    };
    img.src = url;
  }

  let nowPlayingLightSeq = 0;
  function applyNowPlayingLight(doc, url, wash = null) {
    const seq = ++nowPlayingLightSeq;
    sampleArtLight(
      doc,
      url,
      (light, px, img) => {
        if (seq !== nowPlayingLightSeq) return;
        const s = doc.documentElement.style;
        s.setProperty('--np-light', light.light);
        s.setProperty('--np-glow', light.glow);
        s.setProperty('--np-tint', light.tint);
        s.setProperty('--np-ink', light.ink);
        s.setProperty('--np-wash-a', light.washA || light.glow);
        s.setProperty('--np-wash-b', light.washB || light.light);
        s.setProperty('--glow-1', `rgb(${light.glow} / 0.34)`);
        s.setProperty('--glow-2', `rgb(${light.light} / 0.16)`);
        if (wash && typeof wash.setCover === 'function') {
          const palette = root.OctoWash?.paletteFromPixels && px
            ? root.OctoWash.paletteFromPixels(px, 24, 24)
            : [light.washA || light.glow, light.washB || light.light, light.glow, light.ink];
          wash.setCover(url, palette, img || null);
        }
      },
      () => {
        if (seq !== nowPlayingLightSeq) return;
        doc?.getElementById?.('ambient-art')?.classList?.remove('has-art');
        clearNowPlayingLight(doc, wash);
      },
    );
  }

  function clearNowPlayingLight(doc, wash = null) {
    nowPlayingLightSeq += 1;
    const s = doc?.documentElement?.style;
    if (s && typeof s.removeProperty === 'function') {
      s.removeProperty('--np-light');
      s.removeProperty('--np-glow');
      s.removeProperty('--np-tint');
      s.removeProperty('--np-ink');
      s.removeProperty('--np-wash-a');
      s.removeProperty('--np-wash-b');
      s.removeProperty('--glow-1');
      s.removeProperty('--glow-2');
    }
    wash?.clearCover?.();
  }

  // A detail page's own cover lights only that page, never the player
  let pageLightSeq = 0;
  function applyPageLight(doc, url) {
    const seq = ++pageLightSeq;
    doc.documentElement.style.setProperty('--pg-light', NEUTRAL_LIGHT.light);
    sampleArtLight(
      doc,
      url,
      light => {
        if (seq === pageLightSeq) doc.documentElement.style.setProperty('--pg-light', light.light);
      },
      () => {
        if (seq === pageLightSeq) doc.documentElement.style.setProperty('--pg-light', NEUTRAL_LIGHT.light);
      },
    );
  }

  function parseRouteHash(rawHash) {
    const cleaned = String(rawHash || '').replace(/^#\/?/, '').trim();
    if (!cleaned) return { name: 'home' };
    const [pathPart, queryPart = ''] = cleaned.split('?');
    const segs = pathPart.split('/').filter(Boolean).map(s => {
      try { return decodeURIComponent(s); } catch { return s; }
    });
    const params = new URLSearchParams(queryPart);
    const head = segs[0] || 'home';
    // A library list's filters, sort and view ride in ?s= only when they differ from the defaults
    const withState = route => (params.get('s') ? { ...route, state: params.get('s') } : route);
    if (head === 'albums') return withState({ name: 'albums', sort: params.get('sort') || '' });
    if (head === 'album' && segs[1]) return { name: 'album', id: segs[1] };
    if (head === 'artists') return withState({ name: 'artists' });
    if (head === 'songs') return withState({ name: 'songs' });
    if (head === 'wanted') return withState({ name: 'wanted' });
    if (head === 'attention') return withState(segs[1] ? { name: 'attention', kind: segs[1] } : { name: 'attention' });
    if (head === 'trash') return withState({ name: 'trash' });
    if (head === 'smart' && segs[1]) return { name: 'smart', id: segs[1] };
    if (head === 'artist' && segs[1]) return { name: 'artist', id: segs[1] };
    if (head === 'playlists') return { name: 'playlists' };
    if (head === 'playlist' && segs[1]) return { name: 'playlist', id: segs[1] };
    if (head === 'favorites') return { name: 'favorites', tab: params.get('tab') || '' };
    if (head === 'recent') return { name: 'recent' };
    if (head === 'genres') return { name: 'genres' };
    if (head === 'explore') return { name: 'explore' };
    if (head === 'genre' && segs[1]) return { name: 'genre', genre: segs[1] };
    if (head === 'search') return { name: 'search', q: params.get('q') || '' };
    if (head === 'settings') {
      const tab = SETTINGS_TABS.includes(segs[1]) ? segs[1] : 'playback';
      return { name: 'settings', tab };
    }
    if (root.OctoPlayerPages?.has(head)) return { name: head };
    return { name: 'home' };
  }

  const DEFAULT_ART_FALLBACK = '<svg class="ic" aria-hidden="true"><use href="#pi-note"/></svg>';
  const PLAYLIST_ART_FALLBACK = '<svg class="ic" aria-hidden="true"><use href="#pi-playlist"/></svg>';

  function buildArtHtml(url, fallbackHtml = DEFAULT_ART_FALLBACK, { lazy = true } = {}) {
    const fallback = `<span class="art-fallback" aria-hidden="true">${fallbackHtml}</span>`;
    if (!url) return fallback;
    const loadingAttrs = lazy ? ' loading="lazy" decoding="async"' : ' decoding="async"';
    return `${fallback}<img src="${esc(url)}" alt="" data-art-img="1"${loadingAttrs} />`;
  }

  function bindArtImageListeners(doc) {
    if (!doc || typeof doc.addEventListener !== 'function') return;
    doc.addEventListener('load', ev => {
      const img = ev.target;
      if (!img || String(img.tagName || '').toUpperCase() !== 'IMG' || img.dataset?.artImg !== '1') return;
      const parent = img.parentElement;
      parent?.querySelector?.('.art-fallback')?.remove();
      if (parent && parent.id === 'imm-art') {
        doc.getElementById('imm-bg-art')?.classList.add('has-art');
      }
    }, true);
    doc.addEventListener('error', ev => {
      const img = ev.target;
      if (!img || String(img.tagName || '').toUpperCase() !== 'IMG' || img.dataset?.artImg !== '1') return;
      const parent = img.parentElement;
      img.remove();
      if (parent && parent.id === 'imm-art') {
        doc.getElementById('imm-bg-art')?.classList.remove('has-art');
      }
    }, true);
  }

  const INITIAL_SCAN_POLL_MS = 3000;

  function formatScanningLibraryMessage(scanStatus) {
    const count = Math.max(0, Math.floor(Number(scanStatus?.count) || 0));
    if (count > 0) {
      return `Indexed ${count.toLocaleString('en-US')} ${count === 1 ? 'song' : 'songs'} so far. Your music will appear automatically as soon as the scan finishes.`;
    }
    return 'Finding and indexing songs in your music folder. Your music will appear automatically as soon as tracks are ready.';
  }

  function renderScanningLibraryCard(scanStatus) {
    const count = Math.max(0, Math.floor(Number(scanStatus?.count) || 0));
    const msg = formatScanningLibraryMessage(scanStatus);
    return `
      <div class="state-card is-scanning" role="status" aria-live="polite">
        <div class="state-mark" aria-hidden="true"></div>
        <h3>Octo is scanning your library</h3>
        <p id="scan-live-count">${esc(msg)}</p>
        <button type="button" class="btn btn-ghost" id="btn-scan-show-now" data-scan-show-now${count > 0 ? '' : ' hidden'}>Show songs indexed so far</button>
      </div>`;
  }

  function normalizeCommandText(value) {
    return String(value || '')
      .normalize('NFD')
      .replace(/[\u0300-\u036f]/g, '')
      .toLowerCase();
  }

  function scoreCommandMatch(tokens, primaryText, secondaryText = '') {
    if (!tokens.length) return 1;
    const primary = normalizeCommandText(primaryText);
    const combined = `${primary} ${normalizeCommandText(secondaryText)}`.trim();
    for (let i = 0; i < tokens.length; i += 1) {
      if (!combined.includes(tokens[i])) return -1;
    }
    const first = tokens[0];
    if (primary.startsWith(first)) return 3;
    if (primary.includes(first)) return 2;
    return 1;
  }

  function stepCommandPaletteIndex(currentIndex, key, count) {
    const total = Math.max(0, Math.floor(Number(count) || 0));
    if (!total) return -1;
    const cur = Number.isFinite(currentIndex) ? Math.floor(currentIndex) : -1;
    if (key === 'ArrowDown') return cur < 0 ? 0 : (cur + 1) % total;
    if (key === 'ArrowUp') return cur <= 0 ? total - 1 : cur - 1;
    if (key === 'Home') return 0;
    if (key === 'End') return total - 1;
    return Math.max(0, Math.min(total - 1, cur < 0 ? 0 : cur));
  }

  function buildCommandPaletteItems(query, context = {}) {
    const q = normalizeCommandText(String(query || '').trim());
    const tokens = q ? q.split(/\s+/).filter(Boolean) : [];
    const ctx = context && typeof context === 'object' ? context : {};
    const currentTheme = String(ctx.currentTheme || 'dark').toLowerCase();
    const isAdmin = Boolean(ctx.isAdmin);
    const octoAdmin = Boolean(ctx.octoAdmin);
    const includeWanted = octoAdmin && ctx.hasWanted !== false;

    const actionDefs = [
      { id: 'act-home', title: 'Home', subtitle: 'Library overview', icon: 'pi-home', route: 'home', keywords: 'start overview jump back' },
      { id: 'act-songs', title: 'Songs', subtitle: 'Browse all tracks', icon: 'pi-note', route: 'songs', keywords: 'tracks library music' },
      { id: 'act-albums', title: 'Albums', subtitle: 'Browse album grid', icon: 'pi-disc', route: 'albums', keywords: 'records library' },
      { id: 'act-artists', title: 'Artists', subtitle: 'Browse artists', icon: 'pi-users', route: 'artists', keywords: 'musicians bands' },
      { id: 'act-genres', title: 'Genres', subtitle: 'Browse by genre', icon: 'pi-tag', route: 'genres', keywords: 'styles' },
      { id: 'act-playlists', title: 'Playlists', subtitle: 'Your playlists', icon: 'pi-playlist', route: 'playlists', keywords: 'mixes smart' },
      { id: 'act-favorites', title: 'Favorites', subtitle: 'Starred music', icon: 'pi-heart', route: 'favorites', keywords: 'starred loved hearts' },
      { id: 'act-recent', title: 'Recently added', subtitle: 'Latest additions', icon: 'pi-clock', route: 'recent', keywords: 'new albums latest' },
      { id: 'act-radio', title: 'Live radio', subtitle: 'Internet radio stations', icon: 'pi-radio', route: 'explore', keywords: 'stations stream explore' },
      { id: 'act-account', title: 'Change password', subtitle: 'Your account', icon: 'pi-key', route: 'account', keywords: 'password account security sign in' },
      { id: 'act-shares', title: 'Your shares', subtitle: 'Listening links you made', icon: 'pi-share', route: 'shares', keywords: 'share links public copy' },
      { id: 'act-shuffle', title: 'Shuffle library', subtitle: 'Play 50 random songs', icon: 'pi-shuffle', action: 'shuffle', keywords: 'random mix play' },
      { id: 'act-settings', title: 'Open Settings', subtitle: 'Audio, EQ, appearance, shortcuts', icon: 'pi-gear', action: 'settings', keywords: 'preferences equalizer audio theme' },
      { id: 'act-theme-dark', title: 'Switch theme: Dark', subtitle: currentTheme === 'dark' ? 'Active theme' : 'Smoked dark appearance', icon: 'pi-moon', action: 'theme', value: 'dark', keywords: 'switch theme dark mode appearance' },
      { id: 'act-theme-oled', title: 'Switch theme: OLED', subtitle: currentTheme === 'oled' ? 'Active theme' : 'True black appearance', icon: 'pi-moon', action: 'theme', value: 'oled', keywords: 'switch theme oled black amoled appearance' },
      { id: 'act-theme-daylight', title: 'Switch theme: Daylight', subtitle: currentTheme === 'daylight' ? 'Active theme' : 'Light paper appearance', icon: 'pi-moon', action: 'theme', value: 'daylight', keywords: 'switch theme daylight light mode appearance' },
    ];

    if (isAdmin) {
      actionDefs.push({ id: 'act-radio-stations', title: 'Edit radio stations', subtitle: 'Add, change or delete stations', icon: 'pi-radio', route: 'radio-stations', keywords: 'radio stations stream add internet' });
      actionDefs.push({
        id: 'act-admin',
        title: 'Server dashboard',
        subtitle: 'Open /admin console',
        icon: 'pi-sliders',
        action: 'admin',
        keywords: 'admin server dashboard manage',
      });
    }
    if (octoAdmin) {
      actionDefs.push(
        { id: 'act-attention', title: 'Needs attention', subtitle: 'Library health and fixes', icon: 'pi-bell', route: 'attention', keywords: 'issues duplicates missing lyrics library' },
        { id: 'act-trash', title: 'Trash', subtitle: 'Removed items you can restore', icon: 'pi-trash', route: 'trash', keywords: 'deleted removed restore put back' },
      );
      if (includeWanted) {
        actionDefs.push({
          id: 'act-wanted',
          title: 'Wanted',
          subtitle: 'Tracked downloads and missing music',
          icon: 'pi-signal',
          route: 'wanted',
          keywords: 'downloads missing acquisitions wanted',
        });
      }
    }

    const dedupeById = list => {
      const seen = new Set();
      const out = [];
      for (const entry of list) {
        if (!entry || entry.id === undefined || entry.id === null) continue;
        const key = String(entry.id);
        if (seen.has(key)) continue;
        seen.add(key);
        out.push(entry);
      }
      return out;
    };

    const pickMatches = (rawList, limit, mapFn, remoteIds = null) => {
      const scored = [];
      for (let i = 0; i < rawList.length; i += 1) {
        const entry = rawList[i];
        const mapped = mapFn(entry);
        if (!mapped) continue;
        let score = scoreCommandMatch(tokens, mapped.title, `${mapped.subtitle || ''} ${mapped.keywords || ''}`);
        if (score < 0 && remoteIds && entry && entry.id !== undefined && entry.id !== null && remoteIds.has(String(entry.id))) {
          score = 1;
        }
        if (score < 0) continue;
        scored.push({ score, order: i, item: mapped });
      }
      scored.sort((a, b) => (b.score - a.score) || (a.order - b.order));
      return scored.slice(0, limit).map(s => s.item);
    };

    const groups = [];
    const matchedActions = pickMatches(actionDefs, tokens.length ? 8 : actionDefs.length, a => ({
      id: a.id,
      kind: 'action',
      group: 'actions',
      title: a.title,
      subtitle: a.subtitle,
      tag: a.route ? 'Go to' : 'Action',
      icon: a.icon,
      route: a.route || '',
      action: a.action || '',
      value: a.value || '',
      keywords: a.keywords || '',
      payload: a,
    }));
    if (matchedActions.length) {
      groups.push({ id: 'actions', label: 'Actions', items: matchedActions });
    }

    const playlists = dedupeById(Array.isArray(ctx.playlists) ? ctx.playlists : []);
    if (!tokens.length) {
      const quickPlaylists = playlists.slice(0, 5).map(pl => ({
        id: `pl-${pl.id}`,
        kind: 'playlist',
        group: 'playlists',
        title: pl.name || 'Untitled playlist',
        subtitle: pl.songCount !== undefined ? `${pl.songCount} ${Number(pl.songCount) === 1 ? 'song' : 'songs'}` : 'Playlist',
        tag: 'Playlist',
        icon: 'pi-playlist',
        coverArt: pl.coverArt || '',
        payload: pl,
      }));
      if (quickPlaylists.length) {
        groups.push({ id: 'playlists', label: 'Playlists', items: quickPlaylists });
      }
    } else {
      const remoteSongs = Array.isArray(ctx.remote?.songs) ? ctx.remote.songs : [];
      const remoteAlbums = Array.isArray(ctx.remote?.albums) ? ctx.remote.albums : [];
      const remoteArtists = Array.isArray(ctx.remote?.artists) ? ctx.remote.artists : [];
      const toIdSet = list => new Set(
        list
          .filter(x => x && x.id !== undefined && x.id !== null)
          .map(x => String(x.id)),
      );
      const remoteSongIds = toIdSet(remoteSongs);
      const remoteAlbumIds = toIdSet(remoteAlbums);
      const remoteArtistIds = toIdSet(remoteArtists);

      const songs = dedupeById([
        ...remoteSongs,
        ...(Array.isArray(ctx.songs) ? ctx.songs : []),
      ]);
      const albums = dedupeById([
        ...remoteAlbums,
        ...(Array.isArray(ctx.albums) ? ctx.albums : []),
      ]);
      const artists = dedupeById([
        ...remoteArtists,
        ...(Array.isArray(ctx.artists) ? ctx.artists : []),
      ]);

      const matchedSongs = pickMatches(songs, 6, s => ({
        id: `song-${s.id}`,
        kind: 'song',
        group: 'songs',
        title: s.title || 'Untitled',
        subtitle: [s.artist, s.album].filter(Boolean).join(' · '),
        tag: 'Play',
        icon: 'pi-note',
        coverArt: s.coverArt || s.albumId || s.id || '',
        payload: s,
      }), remoteSongIds);
      if (matchedSongs.length) groups.push({ id: 'songs', label: 'Songs', items: matchedSongs });

      const matchedAlbums = pickMatches(albums, 4, a => ({
        id: `album-${a.id}`,
        kind: 'album',
        group: 'albums',
        title: a.name || a.title || 'Untitled Album',
        subtitle: [a.artist, a.year ? String(a.year) : ''].filter(Boolean).join(' · '),
        tag: 'Album',
        icon: 'pi-disc',
        coverArt: a.coverArt || a.id || '',
        payload: a,
      }), remoteAlbumIds);
      if (matchedAlbums.length) groups.push({ id: 'albums', label: 'Albums', items: matchedAlbums });

      const matchedArtists = pickMatches(artists, 4, ar => ({
        id: `artist-${ar.id}`,
        kind: 'artist',
        group: 'artists',
        title: ar.name || 'Unknown Artist',
        subtitle: ar.albumCount !== undefined ? `${ar.albumCount} ${Number(ar.albumCount) === 1 ? 'album' : 'albums'}` : 'Artist',
        tag: 'Artist',
        icon: 'pi-users',
        coverArt: ar.coverArt || '',
        roundIcon: true,
        payload: ar,
      }), remoteArtistIds);
      if (matchedArtists.length) groups.push({ id: 'artists', label: 'Artists', items: matchedArtists });

      const matchedPlaylists = pickMatches(playlists, 4, pl => ({
        id: `pl-${pl.id}`,
        kind: 'playlist',
        group: 'playlists',
        title: pl.name || 'Untitled playlist',
        subtitle: pl.songCount !== undefined ? `${pl.songCount} ${Number(pl.songCount) === 1 ? 'song' : 'songs'}` : 'Playlist',
        tag: 'Playlist',
        icon: 'pi-playlist',
        coverArt: pl.coverArt || '',
        payload: pl,
      }));
      if (matchedPlaylists.length) groups.push({ id: 'playlists', label: 'Playlists', items: matchedPlaylists });
    }

    const items = [];
    for (const g of groups) {
      for (const it of g.items) items.push(it);
    }
    return { groups, items };
  }

  function boot() {
    const doc = document;
    const $ = id => doc.getElementById(id);
    bindArtImageListeners(doc);

    const connectKit = root.OctoConnect;
    const connectIdentity = connectKit.loadIdentity({
      local: window.localStorage,
      session: window.sessionStorage,
      userAgent: window.navigator?.userAgent || '',
    });
    let connectSettings = connectKit.loadSettings(window.localStorage);

    const client = root.OctoSubsonic.createClient({
      storage: window.localStorage,
      baseOrigin: '',
      deviceHeaders: () => connectKit.deviceHeaders(connectIdentity),
    });

    const prefs = root.OctoPlayerPrefs
      ? root.OctoPlayerPrefs.createPrefsStore({
          storage: window.localStorage,
          username: client.getSession()?.username || 'guest',
        })
      : null;

    const dsp = root.OctoPlayerDsp
      ? root.OctoPlayerDsp.createDspChain({
          deckA: $('audio-el'),
          deckB: $('audio-deck-b'),
        })
      : null;

    const initialDevicePrefs = prefs?.getDevice?.() || {};
    const initialPrefersLight = typeof window !== 'undefined'
      && typeof window.matchMedia === 'function'
      && window.matchMedia('(prefers-color-scheme: light)').matches;
    const initialTheme = initialDevicePrefs.theme === 'system'
      ? (initialPrefersLight ? 'daylight' : 'dark')
      : (initialDevicePrefs.theme || 'dark');
    const initialReducedMotion = initialDevicePrefs.motionMode === 'reduced'
      || (initialDevicePrefs.motionMode !== 'full'
        && typeof window !== 'undefined'
        && typeof window.matchMedia === 'function'
        && window.matchMedia('(prefers-reduced-motion: reduce)').matches);

    const wash = root.OctoWash?.createWashController
      ? root.OctoWash.createWashController({
          canvas: $('ambient-wash-canvas'),
          doc,
          win: window,
          theme: initialTheme,
          glow: initialDevicePrefs.dynamicGlow !== false,
          reducedMotion: initialReducedMotion,
        })
      : null;

    function tabStorage() {
      try { return window.sessionStorage || null; } catch { return null; }
    }

    let liveChannel = null;
    if (typeof BroadcastChannel === 'function') {
      try {
        liveChannel = new BroadcastChannel(LIVE_CHANNEL_NAME);
      } catch {}
    }
    if (liveChannel && typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
      window.addEventListener('pagehide', () => {
        if (liveChannel) {
          try { liveChannel.close(); } catch {}
          liveChannel = null;
        }
      });
    }
    const faviconState = { lastUrl: null, seq: 0 };
    let lastLiveSig = null;

    const ui = {
      backLayers: root.OctoBackLayers?.createBackLayers({ win: window }) || null,
      pages: root.OctoPageScroll?.createPageScroll({ win: window, stage: () => $('main-stage'), storage: tabStorage() }) || null,
      firstVisit: root.OctoFirstVisit?.create({ doc, win: window, storage: window.localStorage }) || null,
      keeper: root.OctoStageKeeper?.createStageKeeper({
        win: window,
        areas: () => ['main-stage', 'queue-drawer-list', 'imm-queue-panel', 'sidebar-playlist-list'].map($).filter(Boolean),
        bring: (id, top) => Boolean(manage?.bringTo?.(id, top)),
      }) || null,
      stagePage: '',
      stageKept: false,
      stageEntered: false,
      view: 'home', // home | albums | album | artists | artist | playlists | playlist | favorites | explore | genre | search
      albumSort: 'newest',
      albumOffset: 0,
      albumsLoaded: [],
      favTab: 'songs',
      immTab: 'lyrics',
      immPanelHidden: false,
      queueTab: 'upnext',
      playlists: [],
      detailSongs: [],
      detailAlbum: null,
      detailArtist: null,
      stageTracks: new Map(),
      stageAlbums: new Map(),
      stageArtists: new Map(),
      radioStations: new Map(),
      userProfile: null,
      dashboardPort: null,
      extensions: [],
      extensionsRead: false,
      extensionsTries: 0,
      extensionsTimer: null,
      supportsRadioDiscovery: false,
      supportsSongFix: false,
      supportsStreamVersions: false,
      supportsManage: false,
      supportsLyricsChoice: false,
      supportsRadioFollowUp: false,
      searchTimer: null,
      searchQuery: '',
      lastArtId: '',
      lastAnnouncedTrackId: '',
      lyricsSongId: '',
      lyrics: { synced: false, lines: [] },
      activeLyricIdx: -1,
      authMode: 'password',
      viewNonce: 0,
      historyStack: [],
      forwardStack: [],
      activePlaylistId: '',
      accountAnchor: null,
      closeSongsFilterMenu: null,
      expectedHash: '',
      isSeekingDock: false,
      isSeekingImm: false,
      lastRatingSig: '',
      lastQueueSig: '',
      lastRowPlayingSig: '',
      lastModalTrigger: null,
      modalOnClose: null,
      modalSessionId: 0,
      modalCardClass: '',
      profilePromise: null,
      lastUndo: null,
      showRemaining: (() => {
        try { return window.localStorage?.getItem('octo.player.timeLeft') === '1'; } catch { return false; }
      })(),
      lastTickDuration: 0,
      busyTimer: null,
      isBufferingVisual: false,
      lastRingPct: 0,
      lastRingTrackId: '',
      overlayTimers: new Map(),
      songsSort: 'created',
      songsDir: 'desc',
      artistSort: 'az',
      albumsFilter: '',
      viewAbort: null,
      songsObserver: null,
      scanWatch: null,
    };

    const viewCache = {
      home: null,
      songs: null,
      albums: new Map(),
      artists: null,
      playlists: null,
      favorites: null,
      songsInFlight: null,
      homePrewarmTimer: null,
    };

    function makeAbortError() {
      const err = new Error('Request cancelled.');
      err.name = 'AbortError';
      err.aborted = true;
      return err;
    }

    function clearViewCache() {
      if (typeof stopInitialLibraryScanWatch === 'function') stopInitialLibraryScanWatch();
      if (viewCache.homePrewarmTimer !== null) {
        clearTimeout(viewCache.homePrewarmTimer);
        viewCache.homePrewarmTimer = null;
      }
      if (ui.viewAbort) {
        try { ui.viewAbort.abort(); } catch {}
        ui.viewAbort = null;
      }
      if (ui.songsObserver) {
        try { ui.songsObserver.disconnect(); } catch {}
        ui.songsObserver = null;
      }
      if (viewCache.songsInFlight) {
        try { viewCache.songsInFlight.abort(); } catch {}
        viewCache.songsInFlight = null;
      }
      viewCache.home = null;
      viewCache.songs = null;
      viewCache.albums.clear();
      viewCache.artists = null;
      viewCache.playlists = null;
      viewCache.favorites = null;
    }

    const acq = {
      phases: new Map(),
      landed: new Map(),
      albumMeta: new Map(),
      albumTracks: new Map(),
      timer: null,
      inFlightPoll: false,
      consecutiveErrors: 0,
      gen: 0,
    };

    function resolveLandedSongId(songId) {
      const id = String(songId || '');
      return (id && acq.landed.get(id)) || id;
    }

    function relatedTrackIds(songId) {
      const id = String(songId || '');
      const ids = new Set();
      if (!id) return ids;
      ids.add(id);
      const mapped = acq.landed.get(id);
      if (mapped) ids.add(mapped);
      for (const [extId, libId] of acq.landed.entries()) {
        if (libId === id || (mapped && libId === mapped)) {
          ids.add(extId);
          ids.add(libId);
        }
      }
      return ids;
    }

    function isExternalLive(item) {
      return isExternalItem(item, acq.landed);
    }

    function albumNeedsLibraryAdd(album) {
      if (!album) return false;
      const id = String(album.id || '');
      if (id && acq.landed.has(id)) return false;
      if (isExternalLive(album)) return true;
      const owned = Number(album.ownedCount);
      const total = Number(album.songCount);
      return Number.isFinite(owned) && owned > 0 && Number.isFinite(total) && total > owned;
    }

    function findAlbumAcquisition(albumId, albumName = '', albumArtist = '', missingTrackIds = null, opts = {}) {
      const hasMissingArray = Array.isArray(missingTrackIds);
      const resolvedOpts = !hasMissingArray && missingTrackIds && typeof missingTrackIds === 'object'
        ? missingTrackIds
        : (opts || {});
      const explicitOnly = Boolean(resolvedOpts.explicitOnly || resolvedOpts.forRequestDedup);
      const id = String(albumId || '');
      const trackedIds = hasMissingArray && missingTrackIds.length > 0
        ? missingTrackIds
        : (id ? (acq.albumTracks.get(id) || null) : null);
      if (trackedIds && trackedIds.length > 0) {
        const trackEntries = [];
        for (const tid of trackedIds) {
          const e = acq.phases.get(tid);
          if (e) {
            trackEntries.push(e);
          } else if (acq.landed.has(tid)) {
            trackEntries.push({
              phase: 'done',
              progress: 100,
              error: '',
              libraryId: acq.landed.get(tid),
              kind: 'download',
              album: albumName,
              artist: albumArtist,
            });
          }
        }
        return aggregateAlbumEntries(trackEntries, trackedIds.length);
      }
      if (id && acq.phases.has(id)) return acq.phases.get(id);
      if (albumName && !explicitOnly) {
        const meta = { name: albumName, artist: albumArtist };
        const albumRows = [];
        const trackRows = [];
        for (const [entryId, entry] of acq.phases.entries()) {
          if (entryId === id) continue;
          if (sameAlbumKey(entry.album, entry.artist, meta)) {
            if (entry.kind === 'album') {
              albumRows.push(entry);
            } else {
              trackRows.push(entry);
            }
          }
        }
        if (albumRows.length > 0) {
          const agg = aggregateAlbumEntries(albumRows);
          if (agg && isInFlightPhase(agg.phase)) return agg;
        }
        if (trackRows.length > 0) {
          const agg = aggregateAlbumEntries(trackRows);
          if (agg && isInFlightPhase(agg.phase)) return agg;
        }
      }
      return null;
    }

    function hasInFlightAcquisitions() {
      for (const entry of acq.phases.values()) {
        if (isInFlightPhase(entry.phase)) return true;
      }
      return false;
    }

    function pruneAcqMaps() {
      while (acq.phases.size > MAX_ACQ_ENTRIES) {
        let removed = false;
        for (const [k, v] of acq.phases.entries()) {
          if (!isInFlightPhase(v.phase)) {
            acq.phases.delete(k);
            removed = true;
            break;
          }
        }
        if (!removed) break;
      }
      while (acq.landed.size > MAX_ACQ_ENTRIES) {
        const oldest = acq.landed.keys().next().value;
        if (oldest === undefined) break;
        acq.landed.delete(oldest);
      }
      while (acq.albumMeta.size > MAX_ACQ_ENTRIES) {
        let removed = false;
        for (const k of acq.albumMeta.keys()) {
          const entry = acq.phases.get(k);
          if (!entry || !isInFlightPhase(entry.phase)) {
            acq.albumMeta.delete(k);
            removed = true;
            break;
          }
        }
        if (!removed) break;
      }
      while (acq.albumTracks.size > MAX_ACQ_ENTRIES) {
        let removed = false;
        for (const k of acq.albumTracks.keys()) {
          const entry = acq.phases.get(k);
          if (!entry || !isInFlightPhase(entry.phase)) {
            acq.albumTracks.delete(k);
            removed = true;
            break;
          }
        }
        if (!removed) break;
      }
    }

    function stopAcquisitionPoll() {
      if (acq.timer !== null) {
        clearTimeout(acq.timer);
        acq.timer = null;
      }
    }

    function nextAcqPollDelayMs() {
      if (acq.consecutiveErrors <= 0) return ACQ_POLL_MS;
      return Math.min(ACQ_MAX_BACKOFF_MS, ACQ_POLL_MS * (2 ** Math.min(acq.consecutiveErrors, 4)));
    }

    function scheduleAcquisitionPoll(delayMs = null) {
      if (acq.timer !== null) return;
      if (!client.isSignedIn() || doc.hidden || !hasInFlightAcquisitions()) return;
      const ms = Number.isFinite(delayMs) && delayMs > 0 ? delayMs : nextAcqPollDelayMs();
      acq.timer = setTimeout(() => {
        acq.timer = null;
        pollAcquisitions();
      }, ms);
    }

    function resetAcquisitions() {
      acq.gen += 1;
      stopAcquisitionPoll();
      acq.inFlightPoll = false;
      acq.consecutiveErrors = 0;
      acq.phases.clear();
      acq.landed.clear();
      acq.albumMeta.clear();
      acq.albumTracks.clear();
    }

    function applyMappedAcquisition(key, mapped, now) {
      if (!key || !mapped) return false;
      const prev = acq.phases.get(key);
      const wasDone = prev?.phase === 'done';
      const cleanLibId = mapped.libraryId ? String(mapped.libraryId).trim() : '';
      const next = {
        phase: mapped.phase,
        progress: mapped.progress,
        error: mapped.error,
        libraryId: cleanLibId,
        kind: mapped.kind || prev?.kind || '',
        album: mapped.album || prev?.album || '',
        artist: mapped.artist || prev?.artist || '',
        askedAt: prev?.askedAt || 0,
        lastSeenAt: now,
      };
      acq.phases.set(key, next);
      if (mapped.phase === 'done') {
        if (cleanLibId) {
          acq.landed.set(key, cleanLibId);
        }
        return !wasDone;
      }
      return false;
    }

    function syncTrackHeartOrAdd(btn, track) {
      if (!btn) return;
      if (!track) {
        btn.dataset.mode = 'heart';
        delete btn.dataset.addSongId;
        applyAddPhaseClasses(btn, 'none');
        btn.setAttribute('aria-pressed', 'false');
        btn.setAttribute('aria-label', 'Love track');
        btn.title = 'Love';
        if (btn.dataset.renderSig !== 'heart:empty') {
          btn.dataset.renderSig = 'heart:empty';
          btn.innerHTML = '<svg class="ic" aria-hidden="true"><use href="#pi-heart"/></svg>';
        }
        return;
      }
      const size = btn.id === 'imm-heart' ? 22 : 16;
      if (isExternalLive(track)) {
        const id = String(track.id || '');
        const entry = acq.phases.get(id) || null;
        const phase = entry?.phase || 'none';
        const label = phase === 'none' ? 'Not in your library. Click to add it' : phaseLabel(entry);
        const sig = `add:${id}:${phase}:${entry?.progress ?? ''}`;
        btn.dataset.mode = 'add';
        btn.dataset.addSongId = id;
        btn.removeAttribute('aria-pressed');
        applyAddPhaseClasses(btn, phase);
        btn.setAttribute('aria-label', label);
        btn.title = label;
        if (btn.dataset.renderSig !== sig) {
          btn.dataset.renderSig = sig;
          btn.innerHTML = renderAddButtonInner(entry, size);
        }
        return;
      }
      const loved = Boolean(track.starred);
      const lovedStr = String(loved);
      const sig = `heart:${track.id || ''}:${lovedStr}`;
      btn.dataset.mode = 'heart';
      delete btn.dataset.addSongId;
      applyAddPhaseClasses(btn, 'none');
      btn.setAttribute('aria-pressed', lovedStr);
      btn.setAttribute('aria-label', loved ? 'Remove from favorites' : 'Love track');
      btn.title = loved ? 'Remove from favorites' : 'Love';
      if (btn.dataset.renderSig !== sig) {
        btn.dataset.renderSig = sig;
        btn.innerHTML = `<svg class="ic" aria-hidden="true"><use href="#${loved ? 'pi-heart-fill' : 'pi-heart'}"/></svg>`;
      }
    }

    function syncAcquisitionControls() {
      doc.querySelectorAll('[data-add-library-album]').forEach(btn => {
        const id = btn.dataset.addLibraryAlbum || '';
        const name = btn.dataset.albumName || '';
        const artist = btn.dataset.albumArtist || '';
        const rawMissing = String(btn.dataset.addLibraryMissingTracks || '').trim();
        const missingIds = rawMissing ? rawMissing.split(',').map(s => s.trim()).filter(Boolean) : null;
        const entry = findAlbumAcquisition(id, name, artist, missingIds);
        const phase = entry?.phase || 'none';
        const isDetail = btn.id === 'btn-detail-add-album';
        let defaultLabel = btn.dataset.defaultLabel || (isDetail ? 'Add to library' : `Add ${name || 'album'} to library`);
        if (isDetail && missingIds && missingIds.length > 0 && phase === 'none') {
          const remaining = missingIds.filter(tid => !acq.landed.has(tid) && acq.phases.get(tid)?.phase !== 'done').length;
          if (remaining > 0) {
            defaultLabel = remaining === 1 ? 'Add missing song' : `Add ${remaining} missing songs`;
          }
        }
        const label = phase === 'none' ? defaultLabel : phaseLabel(entry);
        applyAddPhaseClasses(btn, phase);
        btn.setAttribute('aria-label', label);
        btn.title = label;
        const sig = `${isDetail ? 'detail' : 'card'}:${phase}:${entry?.progress ?? ''}:${entry?.error ?? ''}:${defaultLabel}`;
        if (btn.dataset.renderSig !== sig) {
          btn.dataset.renderSig = sig;
          btn.innerHTML = isDetail ? renderDetailAddAlbumContent(entry, defaultLabel) : renderAddButtonInner(entry, 16);
        }
      });
      doc.querySelectorAll('[data-add-library-song]').forEach(btn => {
        const id = btn.dataset.addLibrarySong || '';
        const isSignalBtn = btn.id === 'sp-add-library';
        const landedId = !isSignalBtn && id ? (acq.landed.get(id) || '') : '';
        if (landedId) {
          delete btn.dataset.addLibrarySong;
          delete btn.dataset.songTitle;
          btn.removeAttribute('data-add-library-song');
          btn.removeAttribute('data-song-title');
          btn.classList.remove('add-lib-btn');
          applyAddPhaseClasses(btn, 'none');
          btn.dataset.toggleStar = landedId;
          btn.setAttribute('data-toggle-star', landedId);
          btn.setAttribute('aria-pressed', 'false');
          btn.setAttribute('aria-label', 'Love track');
          btn.title = 'Love';
          btn.dataset.renderSig = `heart:${landedId}:false`;
          btn.innerHTML = '<svg class="ic" aria-hidden="true"><use href="#pi-heart"/></svg>';
          return;
        }
        const entry = acq.phases.get(id)
          || (acq.landed.has(id) ? { phase: 'done', progress: 100, error: '', libraryId: acq.landed.get(id) } : null);
        const phase = entry?.phase || 'none';
        const label = phase === 'none'
          ? (isSignalBtn ? 'Add to library' : 'Not in your library. Click to add it')
          : phaseLabel(entry);
        applyAddPhaseClasses(btn, phase);
        btn.setAttribute('aria-label', label);
        btn.title = label;
        const sig = `${isSignalBtn ? 'sp' : 'row'}:${phase}:${entry?.progress ?? ''}:${entry?.error ?? ''}`;
        if (btn.dataset.renderSig !== sig) {
          btn.dataset.renderSig = sig;
          btn.innerHTML = isSignalBtn ? renderDetailAddAlbumContent(entry) : renderAddButtonInner(entry, 16);
        }
      });
      const curTrack = typeof engine !== 'undefined' && engine?.getSnapshot ? engine.getSnapshot().track : null;
      syncTrackHeartOrAdd($('dock-heart'), curTrack);
      syncTrackHeartOrAdd($('imm-heart'), curTrack);
    }

    async function pollAcquisitions({ isResume = false } = {}) {
      if (acq.inFlightPoll || !client.isSignedIn()) return;
      if (typeof client.getAcquisitions !== 'function') return;
      const gen = acq.gen;
      acq.inFlightPoll = true;
      let abortedByErrorLimit = false;
      try {
        const rows = await client.getAcquisitions({ timeoutMs: 8000 });
        if (gen !== acq.gen || !client.isSignedIn()) return;
        acq.consecutiveErrors = 0;
        const now = Date.now();
        const matchedIds = new Set();
        const mappedRows = [];
        let anyNewlyDone = false;
        let playingTrackLanded = false;
        const curTrackId = String((typeof engine !== 'undefined' && engine?.getSnapshot ? engine.getSnapshot().track?.id : '') || '');

        for (const row of Array.isArray(rows) ? rows : []) {
          const mapped = mapAcquisitionRow(row);
          if (!mapped) continue;
          const rowId = String(row.id || '');
          mappedRows.push({ rowId, row, mapped });
          if (rowId) {
            matchedIds.add(rowId);
            const newlyDone = applyMappedAcquisition(rowId, mapped, now);
            if (newlyDone) {
              anyNewlyDone = true;
              if (curTrackId && rowId === curTrackId) playingTrackLanded = true;
            }
          }
        }

        if (!isResume) {
          for (const [id, entry] of [...acq.phases.entries()]) {
            if (entry.kind === 'album' || matchedIds.has(id) || !isInFlightPhase(entry.phase)) continue;
            const refTime = entry.lastSeenAt || entry.askedAt || 0;
            if (refTime > 0 && (now - refTime) > ACQ_MISSING_GRACE_MS) {
              acq.phases.delete(id);
            }
          }
        }

        const trackedAlbumIds = new Set([...acq.albumMeta.keys(), ...acq.albumTracks.keys()]);
        for (const albumId of trackedAlbumIds) {
          const trackedIds = acq.albumTracks.get(albumId);
          if (Array.isArray(trackedIds) && trackedIds.length > 0) {
            const trackEntries = [];
            for (const tid of trackedIds) {
              const e = acq.phases.get(tid);
              if (e) {
                trackEntries.push(e);
              } else if (acq.landed.has(tid)) {
                trackEntries.push({
                  phase: 'done',
                  progress: 100,
                  error: '',
                  libraryId: acq.landed.get(tid),
                  kind: 'download',
                });
              }
            }
            if (!trackedIds.some(tid => matchedIds.has(tid))) {
              if (!trackEntries.some(e => isInFlightPhase(e.phase))) {
                const prevAlbum = acq.phases.get(albumId);
                if (prevAlbum && isInFlightPhase(prevAlbum.phase)) {
                  acq.phases.delete(albumId);
                }
              }
              continue;
            }
            const agg = aggregateAlbumEntries(trackEntries, trackedIds.length);
            if (agg) {
              matchedIds.add(albumId);
              const meta = acq.albumMeta.get(albumId);
              if (meta) {
                if (!agg.album) agg.album = meta.name;
                if (!agg.artist) agg.artist = meta.artist;
              }
              if (applyMappedAcquisition(albumId, agg, now)) {
                anyNewlyDone = true;
              }
            } else {
              const prevAlbum = acq.phases.get(albumId);
              if (prevAlbum && isInFlightPhase(prevAlbum.phase)) {
                acq.phases.delete(albumId);
              }
            }
            continue;
          }
          const meta = acq.albumMeta.get(albumId);
          if (!meta) continue;
          const prior = meta.priorTrackPhases;
          const exactRows = [];
          const freshTrackRows = [];
          const priorTrackRows = [];
          for (const item of mappedRows) {
            if (item.rowId === albumId) {
              exactRows.push(item.mapped);
            } else if (item.mapped.kind !== 'album' && sameAlbumKey(item.row.album, item.row.artist, meta)) {
              if (prior && prior.has(item.rowId)) {
                const priorPhase = prior.get(item.rowId);
                if (!isInFlightPhase(priorPhase) && item.mapped.phase !== priorPhase) {
                  prior.delete(item.rowId);
                  freshTrackRows.push(item.mapped);
                } else {
                  priorTrackRows.push(item.mapped);
                }
              } else {
                freshTrackRows.push(item.mapped);
              }
            }
          }
          const albumMatched = exactRows.length > 0
            ? exactRows
            : (freshTrackRows.length > 0
              ? freshTrackRows.concat(priorTrackRows.filter(e => isInFlightPhase(e.phase) || e.phase === 'failed'))
              : priorTrackRows.filter(e => isInFlightPhase(e.phase)));
          if (albumMatched.length > 0) {
            const agg = aggregateAlbumEntries(albumMatched);
            if (agg && (exactRows.length > 0 || freshTrackRows.length > 0 || isInFlightPhase(agg.phase))) {
              matchedIds.add(albumId);
              if (!agg.album) agg.album = meta.name;
              if (!agg.artist) agg.artist = meta.artist;
              if (applyMappedAcquisition(albumId, agg, now)) {
                anyNewlyDone = true;
              }
            }
          }
        }

        if (!isResume) {
          for (const [id, entry] of [...acq.phases.entries()]) {
            if (matchedIds.has(id) || !isInFlightPhase(entry.phase)) continue;
            const refTime = entry.lastSeenAt || entry.askedAt || 0;
            if (refTime > 0 && (now - refTime) > ACQ_MISSING_GRACE_MS) {
              acq.phases.delete(id);
            }
          }
        }

        pruneAcqMaps();

        if (anyNewlyDone && typeof viewCache !== 'undefined' && viewCache) {
          viewCache.home = null;
          viewCache.albums.clear();
          viewCache.songs = null;
          viewCache.artists = null;
        }

        syncAcquisitionControls();

        if (playingTrackLanded) {
          if (typeof renderPlayerChrome === 'function' && typeof engine !== 'undefined') {
            ui.lastRatingSig = '';
            renderPlayerChrome(engine.getSnapshot());
          }
          const bd = $('modal-backdrop');
          const modalOpen = Boolean(bd && !bd.hidden && !bd.classList?.contains('is-closing'));
          const isSignalModal = Boolean($('sp-add-library') || $('modal-title')?.textContent === 'Audio Signal Path');
          if (modalOpen && isSignalModal && typeof openSignalPathModal === 'function') {
            openSignalPathModal();
          }
        }
      } catch {
        if (gen !== acq.gen) return;
        acq.consecutiveErrors += 1;
        const now = Date.now();
        const hitLimit = acq.consecutiveErrors >= ACQ_MAX_CONSECUTIVE_ERRORS;
        let mutated = false;
        for (const [id, entry] of [...acq.phases.entries()]) {
          if (!isInFlightPhase(entry.phase)) continue;
          const refTime = entry.lastSeenAt || entry.askedAt || 0;
          const isStaleOptimistic = entry.lastSeenAt === 0 && refTime > 0 && (now - refTime) > ACQ_MISSING_GRACE_MS;
          if (hitLimit || isStaleOptimistic) {
            acq.phases.set(id, {
              ...entry,
              phase: 'failed',
              progress: null,
              error: 'Could not check download status',
            });
            mutated = true;
          }
        }
        if (mutated) {
          pruneAcqMaps();
          syncAcquisitionControls();
        }
        if (hitLimit) {
          abortedByErrorLimit = true;
          stopAcquisitionPoll();
        }
      } finally {
        if (gen === acq.gen) {
          acq.inFlightPoll = false;
          if (!abortedByErrorLimit && hasInFlightAcquisitions() && !doc.hidden && client.isSignedIn()) {
            scheduleAcquisitionPoll();
          } else {
            stopAcquisitionPoll();
          }
        }
      }
    }

    async function resumeAcquisitions() {
      const gen = acq.gen;
      try {
        await pollAcquisitions({ isResume: true });
      } catch {}
      if (gen !== acq.gen) return;
    }

    async function requestAddSong(songId, title = '') {
      const id = String(songId || '');
      if (!id) return;
      if (acq.landed.has(id)) {
        toast('In your library');
        return;
      }
      const existing = acq.phases.get(id);
      if (existing && (isInFlightPhase(existing.phase) || existing.phase === 'done')) {
        toast(phaseLabel(existing));
        return;
      }
      const gen = acq.gen;
      acq.consecutiveErrors = 0;
      acq.phases.set(id, {
        phase: 'waiting',
        progress: null,
        error: '',
        libraryId: '',
        kind: 'download',
        album: '',
        artist: '',
        askedAt: Date.now(),
        lastSeenAt: 0,
      });
      pruneAcqMaps();
      syncAcquisitionControls();
      try {
        await client.star({ id });
        if (gen !== acq.gen) return;
        toast('Adding to your library');
        scheduleAcquisitionPoll();
      } catch (err) {
        if (gen !== acq.gen) return;
        const msg = err?.message || 'Request failed';
        acq.phases.set(id, {
          phase: 'failed',
          progress: null,
          error: msg,
          libraryId: '',
          kind: 'download',
          album: '',
          artist: '',
          askedAt: Date.now(),
          lastSeenAt: 0,
        });
        pruneAcqMaps();
        syncAcquisitionControls();
        toast(msg, 'error');
      }
    }

    async function requestAddTracksForAlbum(albumId, trackIds, albumName = '', albumArtist = '') {
      const id = String(albumId || '');
      const ids = Array.isArray(trackIds)
        ? [...new Set(trackIds.map(t => String(t || '').trim()).filter(Boolean))]
        : [];
      if (!id || !ids.length) return;
      const pendingIds = ids.filter(tid => {
        if (acq.landed.has(tid)) return false;
        const e = acq.phases.get(tid);
        return !e || (!isInFlightPhase(e.phase) && e.phase !== 'done');
      });
      if (!pendingIds.length) {
        const existing = findAlbumAcquisition(id, albumName, albumArtist, ids);
        if (existing) toast(phaseLabel(existing));
        syncAcquisitionControls();
        return;
      }
      const gen = acq.gen;
      const now = Date.now();
      acq.consecutiveErrors = 0;
      acq.albumTracks.set(id, ids);
      if (albumName || albumArtist) {
        acq.albumMeta.set(id, { name: String(albumName || ''), artist: String(albumArtist || '') });
      }
      for (const tid of pendingIds) {
        acq.phases.set(tid, {
          phase: 'waiting',
          progress: null,
          error: '',
          libraryId: '',
          kind: 'download',
          album: String(albumName || ''),
          artist: String(albumArtist || ''),
          askedAt: now,
          lastSeenAt: 0,
        });
      }
      pruneAcqMaps();
      syncAcquisitionControls();
      try {
        await client.star({ id: pendingIds });
        if (gen !== acq.gen) return;
        toast('Adding to your library');
        scheduleAcquisitionPoll();
      } catch (err) {
        if (gen !== acq.gen) return;
        const msg = err?.message || 'Request failed';
        const errAt = Date.now();
        for (const tid of pendingIds) {
          acq.phases.set(tid, {
            phase: 'failed',
            progress: null,
            error: msg,
            libraryId: '',
            kind: 'download',
            album: String(albumName || ''),
            artist: String(albumArtist || ''),
            askedAt: errAt,
            lastSeenAt: 0,
          });
        }
        pruneAcqMaps();
        syncAcquisitionControls();
        toast(msg, 'error');
      }
    }

    async function requestAddAlbum(albumId, albumName = '', albumArtist = '') {
      const id = String(albumId || '');
      if (!id) return;
      const existing = findAlbumAcquisition(id, albumName, albumArtist, null, { explicitOnly: true });
      if (existing && (isInFlightPhase(existing.phase) || existing.phase === 'done')) {
        toast(phaseLabel(existing));
        return;
      }
      const gen = acq.gen;
      if (!isExternalItem({ id }) && typeof client.getAlbum === 'function') {
        try {
          const detail = await client.getAlbum(id);
          if (gen !== acq.gen) return;
          if (!detail) {
            toast('Album not found.', 'error');
            return;
          }
          const missingIds = (detail.song || []).filter(isExternalLive).map(s => String(s.id || '')).filter(Boolean);
          if (missingIds.length > 0) {
            return requestAddTracksForAlbum(
              id,
              missingIds,
              albumName || detail.name || detail.title || '',
              albumArtist || detail.artist || '',
            );
          }
          if (!isExternalLive(detail)) {
            toast('In your library');
            return;
          }
        } catch (err) {
          if (gen !== acq.gen) return;
          toast(err?.message || 'Request failed', 'error');
          return;
        }
      }
      acq.consecutiveErrors = 0;
      if (albumName || albumArtist) {
        const meta = {
          name: String(albumName || ''),
          artist: String(albumArtist || ''),
          priorTrackPhases: new Map(),
        };
        for (const [entryId, entry] of acq.phases.entries()) {
          if (entryId !== id && entry.kind !== 'album' && (!entry.album || sameAlbumKey(entry.album, entry.artist, meta))) {
            meta.priorTrackPhases.set(entryId, entry.phase);
          }
        }
        acq.albumMeta.set(id, meta);
      }
      acq.phases.set(id, {
        phase: 'waiting',
        progress: null,
        error: '',
        libraryId: '',
        kind: 'album',
        album: String(albumName || ''),
        artist: String(albumArtist || ''),
        askedAt: Date.now(),
        lastSeenAt: 0,
      });
      pruneAcqMaps();
      syncAcquisitionControls();
      try {
        await client.star({ albumId: id });
        if (gen !== acq.gen) return;
        toast('Adding to your library');
        scheduleAcquisitionPoll();
      } catch (err) {
        if (gen !== acq.gen) return;
        const msg = err?.message || 'Request failed';
        acq.phases.set(id, {
          phase: 'failed',
          progress: null,
          error: msg,
          libraryId: '',
          kind: 'album',
          album: String(albumName || ''),
          artist: String(albumArtist || ''),
          askedAt: Date.now(),
          lastSeenAt: 0,
        });
        pruneAcqMaps();
        syncAcquisitionControls();
        toast(msg, 'error');
      }
    }

    function stopInitialLibraryScanWatch() {
      const w = ui.scanWatch;
      if (!w) return;
      w.cancelled = true;
      if (w.timer !== null) {
        clearTimeout(w.timer);
        w.timer = null;
      }
      ui.scanWatch = null;
    }

    function pauseInitialLibraryScanWatch() {
      const w = ui.scanWatch;
      if (!w || w.cancelled) return;
      if (w.timer !== null) {
        clearTimeout(w.timer);
        w.timer = null;
      }
    }

    function resumeInitialLibraryScanWatch() {
      const w = ui.scanWatch;
      if (!w || w.cancelled || typeof w.resume !== 'function') return;
      w.resume();
    }

    function watchInitialLibraryScan(viewNonce, onReady) {
      stopInitialLibraryScanWatch();
      if (typeof client?.getScanStatus !== 'function' || viewNonce !== ui.viewNonce) return;
      const pollMs = typeof INITIAL_SCAN_POLL_MS === 'number' && INITIAL_SCAN_POLL_MS > 0 ? INITIAL_SCAN_POLL_MS : 3000;
      const watch = {
        nonce: viewNonce,
        onReady,
        timer: null,
        inFlight: false,
        cancelled: false,
      };
      ui.scanWatch = watch;

      const isAlive = () => (
        !watch.cancelled
        && ui.scanWatch === watch
        && watch.nonce === ui.viewNonce
        && (typeof client.isSignedIn !== 'function' || client.isSignedIn())
      );

      const schedule = () => {
        if (!isAlive()) return;
        if (typeof doc !== 'undefined' && doc?.hidden) return;
        if (watch.timer !== null) clearTimeout(watch.timer);
        watch.timer = setTimeout(() => {
          watch.timer = null;
          poll();
        }, pollMs);
      };

      const poll = async () => {
        if (!isAlive() || watch.inFlight) return;
        if (typeof doc !== 'undefined' && doc?.hidden) return;
        watch.inFlight = true;
        try {
          const status = await client.getScanStatus();
          if (!isAlive()) return;
          if (!status || !status.scanning) {
            stopInitialLibraryScanWatch();
            if (typeof onReady === 'function') onReady(status);
            return;
          }
          const countEl = $('scan-live-count');
          if (countEl && typeof formatScanningLibraryMessage === 'function') {
            countEl.textContent = formatScanningLibraryMessage(status);
          }
          const showBtn = $('btn-scan-show-now');
          if (showBtn) {
            showBtn.hidden = !(Number(status.count) > 0);
          }
        } catch {} finally {
          watch.inFlight = false;
        }
        if (isAlive()) schedule();
      };

      watch.resume = () => {
        if (!isAlive()) return;
        if (watch.timer !== null) {
          clearTimeout(watch.timer);
          watch.timer = null;
        }
        poll();
      };

      schedule();
    }

    function beginViewLoad() {
      if (!ui.stageKept) {
        if (typeof closeItemContextMenu === 'function') closeItemContextMenu();
        ui.stageTracks?.clear?.();
        ui.stageAlbums?.clear?.();
        ui.stageArtists?.clear?.();
      }
      if (typeof stopInitialLibraryScanWatch === 'function') stopInitialLibraryScanWatch();
      if (ui.viewAbort) {
        try { ui.viewAbort.abort(); } catch {}
        ui.viewAbort = null;
      }
      if (ui.songsObserver) {
        try { ui.songsObserver.disconnect(); } catch {}
        ui.songsObserver = null;
      }
      if (typeof AbortController !== 'function') return null;
      const controller = new AbortController();
      ui.viewAbort = controller;
      return controller.signal;
    }

    function prefersReducedMotion() {
      const mode = doc.documentElement?.dataset?.motion;
      if (mode === 'reduced') return true;
      if (mode === 'full') return false;
      return Boolean(typeof window !== 'undefined' && typeof window.matchMedia === 'function' && window.matchMedia('(prefers-reduced-motion: reduce)').matches);
    }

    function isOverlayActive(el) {
      return Boolean(el && !el.hidden && !el.classList?.contains('is-closing'));
    }

    function clearOverlayTimer(el) {
      if (!el) return;
      const key = el.id || el;
      const entry = ui.overlayTimers.get(key);
      if (!entry) return;
      clearTimeout(entry.timer);
      if (entry.onEnd && typeof el.removeEventListener === 'function') {
        el.removeEventListener('animationend', entry.onEnd);
        el.removeEventListener('transitionend', entry.onEnd);
      }
      ui.overlayTimers.delete(key);
    }

    const BACK_CLOSES = {
      'modal-backdrop': () => closeModal(),
      'immersive-view': () => setImmersiveOpen(false),
      'queue-drawer-backdrop': () => toggleQueueDrawer(false),
      'command-palette': () => closeCommandPalette(),
      'account-menu': () => setAccountMenuOpen(false),
      'track-menu': () => closeTrackMenu({ restoreFocus: true }),
      'item-context-menu': () => closeItemContextMenu({ restoreFocus: true }),
      'track-action-menu': () => setTrackMenuOpen(false),
      'radio-mix-popover': () => setRadioMixPopoverOpen(false),
    };
    const BACK_TOUCH_ONLY = new Set(['account-menu', 'track-menu', 'item-context-menu', 'track-action-menu', 'radio-mix-popover']);

    function openBackLayer(id) {
      if (!BACK_CLOSES[id]) return;
      if (BACK_TOUCH_ONLY.has(id) && !window.matchMedia?.('(max-width: 768px), (pointer: coarse)').matches) return;
      ui.backLayers.open(id, BACK_CLOSES[id]);
    }

    function openOverlay(el) {
      if (!el) return;
      if (ui.backLayers) openBackLayer(el.id);
      const alreadyOpen = !el.hidden && el.classList.contains('is-open') && !el.classList.contains('is-closing');
      clearOverlayTimer(el);
      el.classList.remove('is-closing');
      el.hidden = false;
      if (prefersReducedMotion() || alreadyOpen) {
        el.classList.add('is-open');
        return;
      }
      el.classList.remove('is-open');
      void el.offsetWidth;
      el.classList.add('is-open');
    }

    function closeOverlay(el, durationMs = 240, onDone = null) {
      if (!el) {
        if (typeof onDone === 'function') onDone();
        return;
      }
      ui.backLayers?.closed(el.id);
      clearOverlayTimer(el);
      if (el.hidden) {
        el.classList.remove('is-open', 'is-closing');
        if (typeof onDone === 'function') onDone();
        return;
      }
      if (prefersReducedMotion()) {
        el.classList.remove('is-open', 'is-closing');
        el.hidden = true;
        if (typeof onDone === 'function') onDone();
        return;
      }
      el.classList.remove('is-open');
      el.classList.add('is-closing');
      let finished = false;
      const finish = () => {
        if (finished) return;
        finished = true;
        clearOverlayTimer(el);
        el.classList.remove('is-closing');
        el.hidden = true;
        if (typeof onDone === 'function') onDone();
      };
      const onEnd = ev => {
        if (ev && ev.target !== el) return;
        finish();
      };
      if (typeof el.addEventListener === 'function') {
        el.addEventListener('animationend', onEnd);
        el.addEventListener('transitionend', onEnd);
      }
      const timer = setTimeout(finish, durationMs + 60);
      ui.overlayTimers.set(el.id || el, { timer, onEnd });
    }

    function animateStage() {
      const stage = $('main-stage');
      if (stage && typeof stage._octoStageAnimCleanup === 'function') {
        stage._octoStageAnimCleanup();
      }
      if (typeof ui !== 'undefined') {
        if (ui.stageEntered) return;
        ui.stageEntered = true;
        if ((Number(ui.pages?.target?.()) || 0) > 0) return;
      }
      if (prefersReducedMotion() || !stage) return;
      stage.classList.remove('is-entering');
      void stage.offsetWidth;
      stage.classList.add('is-entering');
      let fallbackTimer = null;
      const onEnd = ev => {
        if (ev && ev.target !== stage) return;
        cleanup();
      };
      const cleanup = () => {
        if (fallbackTimer !== null && typeof clearTimeout === 'function') {
          clearTimeout(fallbackTimer);
          fallbackTimer = null;
        }
        stage.classList.remove('is-entering');
        stage.removeEventListener('animationend', onEnd);
        stage.removeEventListener('animationcancel', onEnd);
        if (stage._octoStageAnimCleanup === cleanup) stage._octoStageAnimCleanup = null;
      };
      stage._octoStageAnimCleanup = cleanup;
      stage.addEventListener('animationend', onEnd);
      stage.addEventListener('animationcancel', onEnd);
      if (typeof setTimeout === 'function') {
        fallbackTimer = setTimeout(cleanup, 260);
      }
    }

    function animatePanelIn(panelEl) {
      if (!panelEl || prefersReducedMotion()) return;
      panelEl.classList.remove('is-panel-in');
      void panelEl.offsetWidth;
      panelEl.classList.add('is-panel-in');
      const onEnd = ev => {
        if (ev && ev.target !== panelEl) return;
        panelEl.classList.remove('is-panel-in');
        panelEl.removeEventListener('animationend', onEnd);
      };
      panelEl.addEventListener('animationend', onEnd);
    }

    function triggerPop(el) {
      if (!el || prefersReducedMotion()) return;
      el.classList.remove('is-popping');
      void el.offsetWidth;
      el.classList.add('is-popping');
      const onEnd = () => {
        el.classList.remove('is-popping');
        el.removeEventListener('animationend', onEnd);
      };
      el.addEventListener('animationend', onEnd);
    }

    function triggerNudge(el, dir) {
      if (!el || prefersReducedMotion()) return;
      const cls = dir === 'left' ? 'is-nudging-left' : 'is-nudging-right';
      el.classList.remove('is-nudging-left', 'is-nudging-right');
      void el.offsetWidth;
      el.classList.add(cls);
      const onEnd = () => {
        el.classList.remove(cls);
        el.removeEventListener('animationend', onEnd);
      };
      el.addEventListener('animationend', onEnd);
    }

    function syncSlidingThumb(container, thumbEl, activeSelector, instant = false) {
      if (!container || !thumbEl) return;
      if (prefersReducedMotion()) {
        container.classList.remove('has-thumb');
        thumbEl.style.opacity = '0';
        return;
      }
      const active = container.querySelector(activeSelector);
      if (!active) {
        thumbEl.style.opacity = '0';
        return;
      }
      const vertical = container.dataset?.orient === 'vertical';
      if (vertical) {
        const height = active.offsetHeight || 0;
        if (height <= 0) {
          container.classList.remove('has-thumb');
          thumbEl.style.opacity = '0';
          return;
        }
        let top = active.offsetTop || 0;
        let parent = active.offsetParent;
        while (parent && parent !== container && container.contains?.(parent)) {
          top += parent.offsetTop || 0;
          parent = parent.offsetParent;
        }
        const wasVisible = thumbEl.style.opacity === '1' && container.classList.contains('has-thumb');
        if (instant || !wasVisible) {
          const prevTransition = thumbEl.style.transition;
          thumbEl.style.transition = 'none';
          thumbEl.style.height = `${height}px`;
          thumbEl.style.transform = `translateY(${top}px)`;
          void thumbEl.offsetWidth;
          thumbEl.style.transition = prevTransition || '';
        } else {
          thumbEl.style.height = `${height}px`;
          thumbEl.style.transform = `translateY(${top}px)`;
        }
        container.classList.add('has-thumb');
        thumbEl.style.opacity = '1';
        return;
      }
      const width = active.offsetWidth || 0;
      if (width <= 0) {
        container.classList.remove('has-thumb');
        thumbEl.style.opacity = '0';
        return;
      }
      const left = active.offsetLeft || 0;
      const wasVisible = thumbEl.style.opacity === '1' && container.classList.contains('has-thumb');
      if (instant || !wasVisible) {
        const prevTransition = thumbEl.style.transition;
        thumbEl.style.transition = 'none';
        thumbEl.style.width = `${width}px`;
        thumbEl.style.transform = `translateX(${left}px)`;
        void thumbEl.offsetWidth;
        thumbEl.style.transition = prevTransition || '';
      } else {
        thumbEl.style.width = `${width}px`;
        thumbEl.style.transform = `translateX(${left}px)`;
      }
      container.classList.add('has-thumb');
      thumbEl.style.opacity = '1';
    }

    function syncNavThumb(instant = false) {
      syncSlidingThumb(doc.querySelector('.nav-list'), $('nav-pill-thumb'), '.nav-item.active, .sidebar-pl-btn.active', instant);
    }

    function syncImmTabThumb(instant = false) {
      syncSlidingThumb(doc.querySelector('.imm-tabs'), $('imm-tabs-thumb'), '.imm-tab.active', instant);
    }

    function syncQueueTabThumb(instant = false) {
      syncSlidingThumb(doc.querySelector('.queue-tabs'), $('queue-tabs-thumb'), '.queue-tab.active', instant);
    }

    function setBufferingState(active) {
      ui.isBufferingVisual = active;
      const dockPlay = $('dock-play');
      const immPlay = $('imm-play');
      const ring = dockPlay?.closest?.('.play-ring');
      if (active) {
        if (ring) ring.dataset.buffering = 'true';
        if (dockPlay) {
          dockPlay.dataset.buffering = 'true';
          dockPlay.setAttribute('aria-busy', 'true');
        }
        if (immPlay) {
          immPlay.dataset.buffering = 'true';
          immPlay.setAttribute('aria-busy', 'true');
        }
      } else {
        if (ring) delete ring.dataset.buffering;
        if (dockPlay) {
          delete dockPlay.dataset.buffering;
          dockPlay.setAttribute('aria-busy', 'false');
        }
        if (immPlay) {
          delete immPlay.dataset.buffering;
          immPlay.setAttribute('aria-busy', 'false');
        }
      }
    }

    function syncBufferingVisual(loading) {
      if (loading) {
        if (ui.isBufferingVisual || ui.busyTimer !== null) return;
        ui.busyTimer = setTimeout(() => {
          ui.busyTimer = null;
          setBufferingState(true);
        }, 300);
      } else {
        if (ui.busyTimer !== null) {
          clearTimeout(ui.busyTimer);
          ui.busyTimer = null;
        }
        setBufferingState(false);
      }
    }

    // Library tools for this sign-in, and what the server offers; both start in enterApp and
    // end in signOutUser
    let manage = null;
    let capabilities = null;

    function announce(message) {
      const el = $('sr-announcer');
      if (!el || !message) return;
      el.textContent = '';
      setTimeout(() => { el.textContent = message; }, 20);
    }

    function applyAppearancePrefs(devicePrefs) {
      const d = devicePrefs || prefs?.getDevice?.() || {};
      const html = doc.documentElement;
      const prefersLight = typeof window !== 'undefined'
        && typeof window.matchMedia === 'function'
        && window.matchMedia('(prefers-color-scheme: light)').matches;
      const resolvedTheme = d.theme === 'system'
        ? (prefersLight ? 'daylight' : 'dark')
        : (d.theme || 'dark');
      html.dataset.theme = resolvedTheme;
      html.dataset.glow = d.dynamicGlow === false ? 'off' : 'on';
      html.dataset.badges = d.showFormatBadges === false ? 'off' : 'on';
      html.dataset.density = d.density || 'comfortable';
      html.dataset.motion = d.motionMode || 'system';
      html.dataset.lyricsSize = d.lyricsSize || 'm';
      const themeMeta = $('meta-theme-color');
      if (themeMeta) {
        themeMeta.setAttribute(
          'content',
          resolvedTheme === 'daylight' ? '#f5f3ef' : (resolvedTheme === 'oled' ? '#000000' : '#0c0c0d'),
        );
      }
      if (typeof wash !== 'undefined' && wash && typeof wash.setAppearance === 'function') {
        wash.setAppearance({
          theme: resolvedTheme,
          glow: d.dynamicGlow !== false,
          reducedMotion: prefersReducedMotion(),
        });
      }
      syncNavThumb(true);
      syncImmTabThumb(true);
      syncQueueTabThumb(true);
    }

    applyAppearancePrefs();
    if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
      const mq = window.matchMedia('(prefers-color-scheme: light)');
      if (typeof mq.addEventListener === 'function') {
        mq.addEventListener('change', () => {
          if (prefs?.getDevice?.().theme === 'system') applyAppearancePrefs();
        });
      }
      const rmq = window.matchMedia('(prefers-reduced-motion: reduce)');
      if (typeof rmq.addEventListener === 'function') {
        rmq.addEventListener('change', () => applyAppearancePrefs());
      }
    }
    if (prefs?.subscribe) {
      prefs.subscribe(({ device, user, scope }) => {
        if (scope === 'device') applyAppearancePrefs(device);
        const autoRadioBox = $('queue-autoradio-toggle');
        if (autoRadioBox) autoRadioBox.checked = user.autoRadio !== false;
      });
    }

    function toast(message, kind = 'info', opts = {}) {
      const host = $('toast-host');
      if (!host) return;
      const text = String(message || '');
      const key = `${kind}:${text}`;
      // Deduplicate identical active toasts and cap the stack to max 2 visible pills. A pinned
      // toast (a library change still running) is never pushed out by a newer message.
      host.querySelectorAll('.toast').forEach(existing => {
        if (existing.dataset?.toastKey === key) existing.remove();
      });
      while (host.children.length >= 2 && host.querySelector('.toast:not([data-pinned])')) {
        host.querySelector('.toast:not([data-pinned])').remove();
      }
      const fallbackTrack = (kind !== 'error' && opts.showArt !== false && typeof engine !== 'undefined')
        ? (engine.getSnapshot?.()?.track || null)
        : null;
      const trackForArt = opts.track || fallbackTrack;
      const artUrl = opts.artUrl || (trackForArt?.coverArt && client?.coverArtUrl ? client.coverArtUrl(trackForArt.coverArt, 96) : '');
      const el = doc.createElement('div');
      el.dataset.toastKey = key;
      el.className = `toast${kind === 'error' ? ' error' : ''}${artUrl ? ' has-art' : ''}`;
      if (artUrl) {
        const img = doc.createElement('img');
        img.src = artUrl;
        img.alt = '';
        img.className = 'toast-art';
        img.loading = 'eager';
        img.decoding = 'async';
        img.addEventListener('error', () => {
          img.remove();
          el.classList.remove('has-art');
        });
        el.appendChild(img);
      } else if (opts.mark === 'device') {
        const mark = doc.createElement('span');
        mark.className = 'toast-mark';
        mark.innerHTML = '<svg class="ic" aria-hidden="true"><use href="#pi-device"/></svg>';
        el.appendChild(mark);
        el.classList.add('has-mark');
      }
      const span = doc.createElement('span');
      span.className = 'toast-msg';
      span.textContent = text;
      el.appendChild(span);
      const hasAction = Boolean(opts.actionLabel && typeof opts.onAction === 'function');
      let timer = null;
      if (hasAction) {
        const btn = doc.createElement('button');
        btn.type = 'button';
        btn.className = 'toast-action';
        btn.textContent = opts.actionLabel;
        btn.addEventListener('click', () => {
          if (timer !== null) {
            clearTimeout(timer);
            timer = null;
          }
          opts.onAction();
          el.remove();
        });
        el.appendChild(btn);
      }
      host.appendChild(el);
      const removeToast = () => {
        if (el.isConnected === false) return;
        if (prefersReducedMotion()) {
          el.remove();
          return;
        }
        el.classList.add('is-leaving');
        setTimeout(() => el.remove(), 190);
      };
      const duration = opts.duration || (hasAction ? 5200 : 3200);
      if (!hasAction) {
        setTimeout(removeToast, duration);
        return;
      }
      const graceMs = 3000;
      let remaining = duration;
      let startedAt = 0;
      let hovered = false;
      let focused = false;
      const dismiss = () => {
        timer = null;
        removeToast();
      };
      const arm = ms => {
        if (timer !== null) clearTimeout(timer);
        remaining = ms;
        startedAt = Date.now();
        timer = setTimeout(dismiss, ms);
      };
      const pause = () => {
        if (timer === null) return;
        const elapsed = Math.max(0, Date.now() - startedAt);
        remaining = Math.max(graceMs, remaining - elapsed);
        clearTimeout(timer);
        timer = null;
      };
      const resume = () => {
        if (hovered || focused || timer !== null || el.isConnected === false) return;
        arm(Math.max(graceMs, remaining));
      };
      el.addEventListener('pointerenter', () => {
        hovered = true;
        pause();
      });
      el.addEventListener('pointerleave', () => {
        hovered = false;
        resume();
      });
      el.addEventListener('focusin', () => {
        focused = true;
        pause();
      });
      el.addEventListener('focusout', ev => {
        if (ev?.relatedTarget && el.contains?.(ev.relatedTarget)) return;
        focused = false;
        resume();
      });
      arm(duration);
    }

    function recordUndo(label, restoreFn) {
      ui.lastUndo = {
        label,
        restore: restoreFn,
        expiresAt: Date.now() + 10000,
      };
    }

    function runUndo({ ignoreExpiry = false } = {}) {
      if (!ui.lastUndo || (!ignoreExpiry && Date.now() > ui.lastUndo.expiresAt)) return false;
      const entry = ui.lastUndo;
      ui.lastUndo = null;
      entry.restore();
      toast(`Restored ${entry.label}.`);
      return true;
    }

    let connectBridge = null;
    let connectUi = null;
    let connectOffers = null;
    let remote = null;
    const controlling = () => Boolean(remote?.targetId());

    function personPlayed({ newList = false } = {}) {
      connectBridge?.personPlayed({ newList });
      connect.cancelSelfMoves();
      connectOffers?.personPlayed();
    }

    function personPaused() {
      connectBridge?.personPaused();
    }

    const localEngine = root.OctoPlayerEngine.createEngine({
      audio: $('audio-el'),
      audioB: $('audio-deck-b'),
      radioAudio: $('audio-radio'),
      client,
      storage: window.localStorage,
      navigatorObj: window.navigator,
      dsp,
      prefs,
      onChange: snap => {
        connectBridge?.changed(snap);
        connectOffers?.setSelfPlaying(snap.playing);
        if (snap.playing) connectUi?.clearBlocked();
        if (controlling()) return;
        renderPlayerChrome(snap);
        followRadio(snap);
      },
      onTick: snap => {
        connectBridge?.ticked(snap);
        if (!controlling()) renderPlaybackTick(snap);
      },
      onError: msg => toast(msg, 'error'),
      onPlayBlocked: () => connectBridge?.playBlocked() === true,
      mediaRouter: () => (controlling() ? engine : null),
      onPersonPlay: personPlayed,
      onPersonPause: personPaused,
      onMediaProgress: () => connectBridge?.mediaProgress(),
      radioDiscoveryAvailable: () => ui.supportsRadioDiscovery,
      savesByIndex: () => (ui.extensionsRead ? hasOpenSubsonicExtension(ui.extensions, 'indexBasedQueue') : null),
    });

    const connect = connectKit.createConnect({
      client,
      identity: connectIdentity,
      onUnknownTransfer: () => connectBridge?.claimPlayback(),
      onView: view => {
        connectBridge?.viewed(view);
        remote?.viewChanged();
        connectOffers?.viewed(view);
        connectUi?.sync();
      },
      onCommand: command => {
        if (command.action?.type === 'loadTransfer') {
          ui.connectFrom = command.action.fromDeviceName || command.fromDeviceName || '';
          ui.connectFromId = command.action.fromDeviceId || command.fromDeviceId || '';
        }
        return connectBridge.apply(command);
      },
      onStatus: status => {
        if (status === 'online') connectBridge?.connected();
        else connectBridge?.stopped();
        connectOffers?.statusChanged(status);
        connectUi?.sync();
      },
    });

    remote = connectKit.createRemote({
      connect,
      onChange: info => connectUi?.remoteChanged(info),
      onFailed: (device, action, result) => connectUi?.remoteFailed(device, action, result),
    });

    const engine = connectKit.routeEngine(localEngine, remote, {
      onPersonPlay: personPlayed,
      onPersonPause: personPaused,
      onLocalOnly: (what, args = []) => {
        if (what === 'setSleepTimer') {
          toast('Set a sleep timer on the device that is playing.', 'info', { showArt: false });
          return;
        }
        toast('Song radio plays on this browser only.', 'info', {
          showArt: false,
          actionLabel: 'Start here',
          onAction: () => {
            remote.release();
            Promise.resolve(localEngine.startSongRadio(...args)).catch(() => {});
          },
        });
      },
    });

    connectBridge = connectKit.createBridge({
      connect,
      engine: localEngine,
      client,
      identity: connectIdentity,
      settings: {
        enabled: () => connectSettings.enabled,
        pauseWhenElsewhere: () => connectSettings.pauseWhenElsewhere,
      },
      resolveStation: findConnectStation,
      onNotice: (message, info) => connectUi?.notice(message, info),
      onBlocked: () => connectUi?.playBlocked(ui.connectFrom, ui.connectFromId),
      onSound: () => connectOffers?.soundStarted(),
      onStartBegan: (commandId, fromDeviceId) => connectOffers?.startBegan(commandId, fromDeviceId),
      onStartEnded: result => connectOffers?.startEnded(result),
      saveQueue: () => localEngine.saveQueueNow(),
      userActivated: () => window.navigator?.userActivation?.hasBeenActive !== false,
    });

    connectOffers = root.OctoConnectUi.createOffers({
      connect,
      capabilities: () => connectBridge.capabilities(),
      startLocal: async action => {
        const result = await connectBridge.startLocal(action);
        if (result?.errorCode === 'autoplay_blocked') connectUi?.playBlocked(action.fromDeviceName || 'another device');
        return result;
      },
      abandonStart: () => connectBridge.abandonStart(),
      cancelStart: () => connectBridge.cancelStart(),
      onChange: () => connectUi?.sync(),
    });
    const connectStores = new Map();

    function connectStore() {
      const username = client.getSession?.()?.username || '';
      if (!client.isSignedIn() || !username) return null;
      const server = window.location?.origin || '';
      const key = `${server}|${username}`;
      if (!connectStores.has(key)) connectStores.set(key, root.OctoConnectUi.createOfferStore(window.localStorage, server, username));
      return connectStores.get(key);
    }

    function barTogglePlay() {
      const here = localEngine.getSnapshot();
      if (!controlling() && !here.playing && connectUi?.offerTakesBarPlay(here.track?.id)) {
        connectUi.tapOffer();
        return;
      }
      engine.togglePlay();
    }

    async function findConnectStation({ stationId, stationUuid }) {
      const matches = s => Boolean(s?.streamUrl) && ((stationId && String(s.id) === String(stationId))
        || (stationUuid && String(s.stationuuid || s.uuid || '') === String(stationUuid)));
      const cached = ui.radioStations instanceof Map ? Array.from(ui.radioStations.values()) : [];
      const known = cached.find(matches);
      if (known) return known;
      const fresh = await client.getInternetRadioStations({ timeoutMs: 1500 }).catch(() => []);
      return (Array.isArray(fresh) ? fresh : []).find(matches) || null;
    }

    function connectWanted() {
      return Boolean(ui.supportsConnect && connectSettings.enabled && client.isSignedIn());
    }

    function syncConnect() {
      connectOffers?.setAccount(connectStore());
      connectOffers?.setConnect(connectWanted(), Boolean(ui.supportsConnectPlaces));
      if (connectWanted()) connect.start();
      else {
        remote.release();
        connect.stop();
      }
      connectUi?.sync();
    }

    function leaveConnect() {
      if (typeof connectUi !== 'undefined' && connectUi?.close) connectUi.close({ restoreFocus: false });
      connectUi?.clearBlocked();
      remote.release();
      connect.leave();
    }

    function setConnectSettings(next) {
      const wasOn = connectSettings.enabled;
      connectSettings = connectKit.saveSettings(window.localStorage, next);
      if (wasOn && !connectSettings.enabled) {
        remote.release();
        connect.leave();
      }
      syncConnect();
    }

    if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
      window.addEventListener('storage', ev => {
        if (ev?.key !== connectKit.SETTINGS_KEY && ev?.key !== null) return;
        const wasOn = connectSettings.enabled;
        connectSettings = connectKit.loadSettings(window.localStorage);
        if (wasOn && !connectSettings.enabled) {
          remote.release();
          connect.leave();
        }
        syncConnect();
      });
    }

    function labelVolume(snap) {
      const device = controlling() ? connectUi.deviceName(remote.targetId()) : '';
      const words = root.OctoConnectUi.volumeWords(device, snap.volume, snap.muted);
      for (const id of ['dock-volume', 'imm-volume']) {
        const slider = $(id);
        if (!slider) continue;
        slider.setAttribute('aria-label', words.label);
        slider.setAttribute('aria-valuetext', words.value);
      }
      const readout = $('dock-vol-readout');
      if (readout) {
        readout.hidden = !words.readout;
        readout.textContent = words.readout;
      }
    }

    function deviceNote(opts) {
      return root.OctoConnectUi.onDeviceNote(controlling() ? connectUi.deviceName(remote.targetId()) : '', opts);
    }

    function onDevice() {
      return deviceNote().end;
    }

    function queueNote(opts) {
      return deviceNote(opts).opts;
    }

    function syncRemoteMediaSession(snap) {
      const ms = navigator.mediaSession;
      if (!ms || typeof MediaMetadata !== 'function') return;
      const track = snap.track;
      const key = `${track?.id || snap.activeRadio?.name || ''}|${snap.deviceName || ''}`;
      if (key !== ui.remoteMediaKey) {
        ui.remoteMediaKey = key;
        const art = track ? client.coverArtUrl?.(track.coverArt || track.id, 512) : '';
        ms.metadata = new MediaMetadata({
          title: track?.title || snap.activeRadio?.name || 'Octo',
          artist: track?.artist || (snap.activeRadio ? 'Live Radio' : ''),
          album: `On ${snap.deviceName || 'another device'}`,
          artwork: art ? [{ src: art, sizes: '512x512', type: 'image/jpeg' }] : [],
        });
      }
      ms.playbackState = snap.playing ? 'playing' : 'paused';
    }

    function playTracksWithUndo(tracks, startIndex = 0, opts = {}) {
      if (controlling()) {
        const target = connectUi.deviceName(remote.targetId());
        const track = tracks[startIndex] || tracks[0] || null;
        Promise.resolve(engine.playTracks(tracks, startIndex)).then(result => {
          if (!result?.ok) return;
          toast(`Playing on ${target}`, 'info', {
            track,
            actionLabel: 'Play here instead',
            onAction: () => {
              remote.release();
              localEngine.playTracks(tracks, startIndex);
            },
          });
        });
        return true;
      }
      const prev = engine.captureQueueState();
      engine.playTracks(tracks, startIndex);
      const activeTrack = tracks[startIndex] || tracks[0] || null;
      if (prev.queue.length > 1) {
        const prevKey = prev.queue.map(t => t.id).join(',');
        const nextKey = tracks.map(t => t.id).join(',');
        if (prevKey !== nextKey) {
          recordUndo('previous queue', () => engine.restoreQueueState(prev));
          toast(opts.toastMessage || 'Queue replaced.', 'info', {
            track: activeTrack,
            actionLabel: 'Undo',
            onAction: () => runUndo({ ignoreExpiry: true }),
          });
          return true;
        }
      }
      return false;
    }

    function clearQueueWithUndo() {
      const prev = engine.captureQueueState();
      if (!prev.queue.length && !engine.getSnapshot().activeRadio) return;
      engine.clearQueue();
      if (prev.queue.length > 0) {
        recordUndo('cleared queue', () => engine.restoreQueueState(prev));
        const where = prev.remoteDeviceId ? connectUi.deviceName(prev.remoteDeviceId) : '';
        toast(where ? `Cleared Up Next on ${where}.` : 'Queue cleared.', 'info', {
          actionLabel: 'Undo',
          onAction: () => runUndo({ ignoreExpiry: true }),
        });
      }
    }

    function syncOverlayScrollLock() {
      const locked = isOverlayActive($('command-palette'))
        || isOverlayActive($('modal-backdrop'))
        || isOverlayActive($('immersive-view'))
        || isOverlayActive($('queue-drawer-backdrop'))
        || Boolean(manage?.isSheetOpen());
      doc.body.classList.toggle('overlay-open', locked);
    }

    const SHEET_BACK_LAYERS = ['manage-inspector', 'manage-smart-see'];

    function syncSheetBackLayers() {
      if (!ui.backLayers) return;
      const sheets = new Map((manage?.backSheets?.() || []).map(sheet => [sheet.key, sheet.close]));
      for (const key of SHEET_BACK_LAYERS) {
        if (!sheets.has(key)) ui.backLayers.closed(key);
        else if (!ui.backLayers.isOpen(key)) ui.backLayers.open(key, sheets.get(key));
      }
    }

    function getFocusable(rootEl) {
      if (!rootEl) return [];
      return Array.from(rootEl.querySelectorAll(
        'button:not([disabled]), a[href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])'
      )).filter(el => el.offsetParent !== null || el === doc.activeElement);
    }

    function openModal(title, html, onMount, { wide = false, onClose = null, cardClass = '', returnFocusTo = null } = {}) {
      if (typeof connectUi !== 'undefined' && connectUi?.close) connectUi.close({ restoreFocus: false });
      if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
      if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
      if (typeof closeTrackMenu === 'function') closeTrackMenu();
      if (typeof closeItemContextMenu === 'function') closeItemContextMenu();
      if (typeof manage !== 'undefined' && manage?.closePop) manage.closePop();
      const bd = $('modal-backdrop');
      if (returnFocusTo) {
        ui.lastModalTrigger = returnFocusTo;
      } else if (!isOverlayActive(bd)) {
        ui.lastModalTrigger = doc.activeElement;
      }
      const replaced = ui.modalOnClose;
      ui.modalOnClose = typeof onClose === 'function' ? onClose : null;
      const sessionId = (Number(ui.modalSessionId) || 0) + 1;
      ui.modalSessionId = sessionId;
      if (replaced) replaced();
      const card = $('modal-card');
      const wasOpen = isOverlayActive(bd);
      let sameCard = false;
      let savedScroll = 0;
      if (card) {
        const prevClass = String(card.dataset?.modalCardClass || ui.modalCardClass || '').trim();
        const nextClass = String(cardClass || '').trim();
        sameCard = wasOpen && Boolean(nextClass) && prevClass === nextClass;
        if (sameCard && typeof card.scrollTop === 'number') savedScroll = card.scrollTop;
        if (prevClass && prevClass !== nextClass) {
          for (const cls of prevClass.split(/\s+/).filter(Boolean)) {
            card.classList.remove(cls);
          }
        }
        ui.modalCardClass = nextClass;
        if (card.dataset) card.dataset.modalCardClass = nextClass;
        if (nextClass && prevClass !== nextClass) {
          for (const cls of nextClass.split(/\s+/).filter(Boolean)) {
            card.classList.add(cls);
          }
        }
        card.classList.toggle('modal-wide', Boolean(wide));
      }
      $('modal-title').textContent = title;
      const body = $('modal-body');
      body.onclick = null;
      body.onkeydown = null;
      body.innerHTML = html;
      openOverlay(bd);
      if (card && typeof card.scrollTop === 'number') card.scrollTop = sameCard ? savedScroll : 0;
      syncOverlayScrollLock();
      if (typeof onMount === 'function') onMount(body, sessionId);
      const focusables = getFocusable(bd);
      if (focusables.length && !bd.contains(doc.activeElement)) {
        focusables[0].focus();
      }
      return sessionId;
    }

    function closeModal() {
      const bd = $('modal-backdrop');
      const trigger = ui.lastModalTrigger;
      ui.lastModalTrigger = null;
      const onClose = ui.modalOnClose;
      ui.modalOnClose = null;
      const activeCardClass = String($('modal-card')?.dataset?.modalCardClass || ui.modalCardClass || '').trim();
      const closedSessionId = (Number(ui.modalSessionId) || 0) + 1;
      ui.modalSessionId = closedSessionId;
      ui.spFocusSel = '';
      const closingBody = $('modal-body');
      if (closingBody) {
        closingBody.onclick = null;
        closingBody.onkeydown = null;
      }
      if (onClose) onClose();
      closeOverlay(bd, 190, () => {
        if (ui.modalSessionId !== closedSessionId) return;
        const card = $('modal-card');
        if (card) {
          card.classList.remove('modal-wide');
          if (activeCardClass) {
            for (const cls of activeCardClass.split(/\s+/).filter(Boolean)) {
              card.classList.remove(cls);
            }
          }
          if (card.dataset) card.dataset.modalCardClass = '';
        }
        ui.modalCardClass = '';
        const body = $('modal-body');
        body.onclick = null;
        body.onkeydown = null;
        body.innerHTML = '';
        syncOverlayScrollLock();
      });
      syncOverlayScrollLock();
      if (trigger && typeof trigger.focus === 'function') {
        try { trigger.focus({ preventScroll: true }); } catch {}
      }
    }

    function syncHistoryButtons() {
      const backBtn = $('btn-nav-back');
      const fwdBtn = $('btn-nav-forward');
      if (backBtn) backBtn.disabled = !ui.historyStack?.length;
      if (fwdBtn) fwdBtn.disabled = !ui.forwardStack?.length;
    }

    function extractHashFromUrl(url) {
      const text = String(url || '');
      const idx = text.indexOf('#');
      return idx >= 0 ? text.slice(idx) : '';
    }

    function replaceHashUrl(targetHash) {
      if (typeof window === 'undefined' || !window.location) return;
      if (window.history && typeof window.history.replaceState === 'function') {
        try {
          window.history.replaceState(window.history.state, '', targetHash);
          return;
        } catch {}
      }
      ui.expectedHash = targetHash;
      window.location.hash = targetHash;
    }

    function reconcileHistoryOnHashChange(oldHash, newHash) {
      if (oldHash === newHash) return;
      if (newHash && ui.historyStack[ui.historyStack.length - 1] === newHash) {
        ui.historyStack.pop();
        if (oldHash && ui.forwardStack[ui.forwardStack.length - 1] !== oldHash) {
          ui.forwardStack.push(oldHash);
          if (ui.forwardStack.length > 40) ui.forwardStack.shift();
        }
      } else if (newHash && ui.forwardStack[ui.forwardStack.length - 1] === newHash) {
        ui.forwardStack.pop();
        if (oldHash && ui.historyStack[ui.historyStack.length - 1] !== oldHash) {
          ui.historyStack.push(oldHash);
          if (ui.historyStack.length > 40) ui.historyStack.shift();
        }
      } else {
        if (oldHash && ui.historyStack[ui.historyStack.length - 1] !== oldHash) {
          ui.historyStack.push(oldHash);
          if (ui.historyStack.length > 40) ui.historyStack.shift();
        }
        ui.forwardStack = [];
      }
      syncHistoryButtons();
    }

    function opensOverPage(hash) {
      return hash.startsWith('#/smart/') && ui.view === 'playlists';
    }

    function pushHash(hashStr) {
      if (typeof window === 'undefined' || !window.location) return;
      const normalized = hashStr.startsWith('#') ? hashStr : `#${hashStr}`;
      const current = ui.backLayers?.ahead() || window.location.hash;
      if (current === normalized) return;
      ui.pages?.fresh(current, normalized, { stay: opensOverPage(normalized) });
      if (current && ui.historyStack[ui.historyStack.length - 1] !== current) {
        ui.historyStack.push(current);
        if (ui.historyStack.length > 40) ui.historyStack.shift();
      }
      ui.forwardStack = [];
      const set = () => {
        ui.expectedHash = normalized;
        window.location.hash = normalized;
      };
      if (ui.backLayers) ui.backLayers.go(normalized, set);
      else set();
      ui.pages?.sync();
      syncHistoryButtons();
    }

    function restoreAddress(hash) {
      const current = window.location.hash;
      if (!hash || current === hash) return;
      if (ui.backLayers && ui.historyStack[ui.historyStack.length - 1] === current) {
        ui.backLayers.go(hash, () => {
          ui.expectedHash = hash;
          window.location.hash = hash;
        });
        return;
      }
      replaceHashUrl(hash);
    }

    function leaveSmartAddress() {
      const from = ui.backLayers?.ahead() || window.location.hash;
      const to = '#/playlists';
      if (!from.startsWith('#/smart')) return;
      if (!ui.backLayers || ui.historyStack[ui.historyStack.length - 1] !== to) {
        replaceHashUrl(to);
        ui.pages?.adopt(to);
        return;
      }
      ui.expectedHash = to;
      ui.backLayers.back(to, () => {
        if (window.location.hash !== to) replaceHashUrl(to);
        ui.pages?.adopt(to);
      });
      reconcileHistoryOnHashChange(from, to);
    }

    function navigateRoute(route, opts = { updateHash: true }) {
      const r = route || { name: 'home' };
      const go = () => {
        const before = window.location?.hash;
        if (opts.hash) {
          pushHash(opts.hash);
          openRoute(r, { updateHash: false });
        } else {
          openRoute(r, { updateHash: opts.updateHash !== false });
        }
        if (opts.updateHash !== false && window.location?.hash === before && !ui.backLayers?.ahead()) ui.pages?.top();
      };
      if (manage && manage.holdsRoute(r, window.location.href, go)) return;
      go();
    }

    function navigateBack(fallbackTarget) {
      const currentHash = typeof window !== 'undefined' && window.location ? window.location.hash : '';
      while (ui.historyStack.length && ui.historyStack[ui.historyStack.length - 1] === currentHash) {
        ui.historyStack.pop();
      }
      const prevHash = ui.historyStack[ui.historyStack.length - 1];
      if (!prevHash) {
        syncHistoryButtons();
        const known = ['songs', 'albums', 'artists', 'genres', 'playlists', 'recent', 'explore'];
        navigateRoute({ name: known.includes(fallbackTarget) ? fallbackTarget : 'home' });
        return;
      }
      const route = parseRouteHash(prevHash);
      const go = () => {
        if (ui.historyStack[ui.historyStack.length - 1] === prevHash) ui.historyStack.pop();
        const cur = typeof window !== 'undefined' && window.location ? window.location.hash : '';
        if (cur && cur !== prevHash && ui.forwardStack[ui.forwardStack.length - 1] !== cur) {
          ui.forwardStack.push(cur);
          if (ui.forwardStack.length > 40) ui.forwardStack.shift();
        }
        ui.pages?.step('back', cur, prevHash);
        replaceHashUrl(prevHash);
        openRoute(route, { updateHash: false });
        syncHistoryButtons();
      };
      if (manage && manage.holdsRoute(route, window.location.href, go)) return;
      go();
    }

    function navigateForward() {
      const currentHash = typeof window !== 'undefined' && window.location ? window.location.hash : '';
      while (ui.forwardStack.length && ui.forwardStack[ui.forwardStack.length - 1] === currentHash) {
        ui.forwardStack.pop();
      }
      const nextHash = ui.forwardStack[ui.forwardStack.length - 1];
      if (!nextHash) {
        syncHistoryButtons();
        return;
      }
      const route = parseRouteHash(nextHash);
      const go = () => {
        if (ui.forwardStack[ui.forwardStack.length - 1] === nextHash) ui.forwardStack.pop();
        const cur = typeof window !== 'undefined' && window.location ? window.location.hash : '';
        if (cur && cur !== nextHash && ui.historyStack[ui.historyStack.length - 1] !== cur) {
          ui.historyStack.push(cur);
          if (ui.historyStack.length > 40) ui.historyStack.shift();
        }
        ui.pages?.step('forward', cur, nextHash);
        replaceHashUrl(nextHash);
        openRoute(route, { updateHash: false });
        syncHistoryButtons();
      };
      if (manage && manage.holdsRoute(route, window.location.href, go)) return;
      go();
    }

    function openRoute(route, opts = { updateHash: false }) {
      const r = route || { name: 'home' };
      const page = JSON.stringify(r);
      if (page !== ui.stagePage) {
        if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
        if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
        if (typeof closeTrackMenu === 'function') closeTrackMenu();
        if (typeof closeItemContextMenu === 'function') closeItemContextMenu();
        ui.keeper?.forgetFocus();
        ui.stagePage = page;
        ui.stageKept = false;
        ui.stageEntered = false;
      }
      if (typeof ui.closeSongsFilterMenu === 'function') ui.closeSongsFilterMenu();
      if (manage && !opts?.preserveManage) manage.routeChanged(r);
      const before = $('main-stage')?.firstElementChild;
      const opening = drawRoute(r, opts);
      if ($('main-stage')?.firstElementChild !== before) ui.stageKept = true;
      return opening;
    }

    function drawRoute(r, opts) {
      if (r.name === 'songs') return showSongs({ ...opts, route: r });
      if (r.name === 'albums') return showAlbums(r.sort || ui.albumSort, { ...opts, route: r });
      if (r.name === 'album' && r.id) return showAlbumDetail(r.id, opts);
      if (r.name === 'artists') return showArtists({ ...opts, route: r });
      if (r.name === 'genres') return showGenres(opts);
      if (r.name === 'recent') return showRecent(opts);
      if (MANAGE_ONLY.has(r.name)) return showManaged(r, opts);
      if (r.name === 'smart' && r.id) return showSmart(r, opts);
      if (r.name === 'artist' && r.id) return showArtistDetail(r.id, opts);
      if (r.name === 'playlists') return showPlaylists(opts);
      if (r.name === 'playlist' && r.id) return showPlaylistDetail(r.id, opts);
      if (r.name === 'favorites') return showFavorites(r.tab || ui.favTab, opts);
      if (r.name === 'explore') return showExplore(opts);
      if (r.name === 'genre' && r.genre) return showGenreDetail(r.genre, opts);
      if (r.name === 'settings') return showSettings(r.tab || 'playback', opts);
      if (r.name === 'search' && r.q) {
        if ($('global-search') && $('global-search').value.trim() !== r.q) $('global-search').value = r.q;
        if ($('search-clear')) $('search-clear').hidden = false;
        if ($('mobile-search') && $('mobile-search').value.trim() !== r.q) $('mobile-search').value = r.q;
        if ($('mobile-search-clear')) $('mobile-search-clear').hidden = false;
        return showSearch(r.q, opts);
      }
      if (typeof playerPagesHost === 'function' && playerPagesHost()?.has(r.name)) return playerPagesHost().show(r, opts);
      return showHome(opts);
    }

    // ── Art helpers ───────────────────────────────────────────────────
    function artImgTag(coverId, size = 300, fallbackHtml = DEFAULT_ART_FALLBACK) {
      const url = client.coverArtUrl(coverId, size);
      return buildArtHtml(url, fallbackHtml, { lazy: true });
    }

    function renderStarButtons(songId, currentRating) {
      const rating = Number(currentRating) || 0;
      let html = '';
      for (let star = 1; star <= 5; star += 1) {
        const filled = star <= rating;
        html += `<button type="button" class="star-btn${filled ? ' filled' : ''}" data-rate-song="${esc(songId)}" data-rate-val="${star}" aria-label="Rate ${star} star${star === 1 ? '' : 's'}">&#9733;</button>`;
      }
      return html;
    }

    function syncTrackRowIndicators(track, isPlaying) {
      doc.querySelectorAll('.track-row[data-song-id]').forEach(row => {
        const active = Boolean(track && row.dataset.songId === track.id);
        row.classList.toggle('is-playing', active);
        row.classList.toggle('is-paused', active && !isPlaying);
        const numEl = row.querySelector('.track-num');
        if (numEl) {
          if (active) {
            if (!numEl.querySelector('.eq-bars')) {
              numEl.innerHTML = '<span class="eq-bars" aria-label="Playing"><i></i><i></i><i></i></span>';
            }
          } else if (numEl.querySelector('.eq-bars')) {
            numEl.textContent = numEl.dataset.trackNum || '';
          }
        }
      });
      doc.querySelectorAll('.m-list[data-m-kind="song"] .m-row[data-m-id]').forEach(row => {
        const active = Boolean(track && row.dataset.mId === String(track.id));
        row.classList.toggle('is-playing', active);
        row.classList.toggle('is-paused', active && !isPlaying);
      });
    }

    function formatSleepBadge(snap) {
      if (!snap || snap.sleepMode === 'off') return '';
      if (snap.sleepMode === 'endOfTrack') return 'End of track';
      if (snap.sleepMode === 'endOfAlbum') return 'End of album';
      const sec = Math.max(0, Number(snap.sleepRemainingSec) || 0);
      return fmtTime(sec);
    }

    // Fast-path ~4 Hz tick updater: touches ONLY seek bars, timers, and lyric highlight (zero DOM rebuilds)
    function renderPlaybackTick(snap) {
      const track = snap.track;
      const radio = snap.activeRadio;
      const hasMedia = Boolean(track || radio);
      const dur = radio ? 0 : Math.max(0, Number(snap.duration) || 0);
      const cur = radio ? 0 : Math.max(0, Number(snap.currentTime) || 0);
      const pct = dur > 0 ? Math.min(100, (cur / dur) * 100) : 0;
      const pctStr = `${pct.toFixed(2)}%`;

      const dockSeek = $('dock-seek');
      if (dockSeek) {
        dockSeek.disabled = !hasMedia || Boolean(radio);
        if (!ui.isSeekingDock) {
          dockSeek.value = String(pct);
          dockSeek.style.setProperty('--range-pct', pctStr);
          if ($('dock-elapsed')) $('dock-elapsed').textContent = radio ? 'LIVE' : fmtTime(cur);
        }
      }
      const durText = radio ? '' : (ui.showRemaining && dur > 0 ? `-${fmtTime(Math.max(0, dur - cur))}` : fmtTime(dur));
      const dockDur = $('dock-duration');
      if (dockDur) {
        dockDur.textContent = durText;
        dockDur.disabled = !hasMedia || Boolean(radio);
      }
      ui.lastTickDuration = dur;
      const mobileProg = $('dock-mobile-progress-fill');
      if (mobileProg && !ui.isSeekingDock) mobileProg.style.width = pctStr;
      const ringFill = $('dock-ring-fill');
      const trackId = radio ? (`radio:${radio.streamUrl}`) : (track?.id || '');
      if (ringFill) {
        const jumped = trackId !== ui.lastRingTrackId || Math.abs(pct - ui.lastRingPct) > 4 || ui.isSeekingDock;
        ringFill.style.opacity = (!hasMedia || radio || pct <= 0.05) ? '0' : '';
        if (jumped) {
          ringFill.style.transition = 'none';
          ringFill.style.strokeDashoffset = (100 - pct).toFixed(2);
          void ringFill.getBoundingClientRect();
          const raf = typeof window !== 'undefined' && typeof window.requestAnimationFrame === 'function'
            ? window.requestAnimationFrame
            : fn => setTimeout(fn, 0);
          raf(() => {
            ringFill.style.transition = '';
          });
        } else {
          ringFill.style.strokeDashoffset = (100 - pct).toFixed(2);
        }
      }
      ui.lastRingPct = pct;
      ui.lastRingTrackId = trackId;

      const immSeek = $('imm-seek');
      if (immSeek) {
        immSeek.disabled = !hasMedia || Boolean(radio);
        if (!ui.isSeekingImm) {
          immSeek.value = String(pct);
          immSeek.style.setProperty('--range-pct', pctStr);
          if ($('imm-elapsed')) $('imm-elapsed').textContent = radio ? 'LIVE' : fmtTime(cur);
        }
      }
      const immDur = $('imm-duration');
      if (immDur) {
        immDur.textContent = durText;
        immDur.disabled = !hasMedia || Boolean(radio);
      }

      const sleepPill = $('dock-sleep-pill');
      const sleepText = $('dock-sleep-text');
      const sleepLabel = formatSleepBadge(snap);
      if (sleepPill && sleepText) {
        sleepPill.hidden = !sleepLabel;
        if (sleepLabel) sleepText.textContent = sleepLabel;
      }

      if (ui.lyrics.synced && !radio) {
        const nextIdx = root.OctoPlayerEngine.findActiveLyricIndex(ui.lyrics.lines, cur);
        if (nextIdx !== ui.activeLyricIdx) {
          ui.activeLyricIdx = nextIdx;
          highlightActiveLyric(nextIdx);
        }
        highlightActiveWords(nextIdx, cur);
      }
    }

    // ── Player Dock, Queue Drawer & Immersive Now Playing ─────────────
    function renderPlayerChrome(snap) {
      const track = snap.track;
      const radio = snap.activeRadio;
      const artId = track ? (track.coverArt || track.albumId || track.id) : '';

      // Dynamic browser tab title
      if (radio) {
        doc.title = `${snap.playing ? '▶ ' : ''}${radio.name} | Octo`;
      } else if (track) {
        const label = [track.title, track.artist].filter(Boolean).join(' · ');
        doc.title = `${snap.playing ? '▶ ' : ''}${label} | Octo`;
      } else {
        doc.title = 'Octo';
      }

      // Announce track change for screen readers
      const announcedId = radio ? `radio:${radio.streamUrl}` : (track ? track.id : '');
      if (announcedId && announcedId !== ui.lastAnnouncedTrackId) {
        ui.lastAnnouncedTrackId = announcedId;
        announce(radio
          ? `Now playing radio: ${radio.name}`
          : `Now playing: ${track.title}${track.artist ? ` by ${track.artist}` : ''}`);
      }

      doc.body.classList.toggle('has-track', Boolean(track || radio));
      if (typeof wash !== 'undefined' && wash) {
        wash.setPlaying(Boolean(snap.playing));
      }
      if (artId && artId !== ui.lastArtId) {
        ui.lastArtId = artId;
        const lightUrl = client.coverArtUrl(artId, 160);
        if (lightUrl) {
          $('ambient-art')?.classList.add('has-art');
          applyNowPlayingLight(doc, lightUrl, typeof wash !== 'undefined' ? wash : null);
        }
      } else if (!artId && ui.lastArtId) {
        ui.lastArtId = '';
        $('ambient-art')?.classList.remove('has-art');
        clearNowPlayingLight(doc, typeof wash !== 'undefined' ? wash : null);
      }

      // Dock track info
      $('dock-title').textContent = radio ? radio.name : (track ? track.title : 'Nothing playing');
      $('dock-sub').textContent = radio
        ? 'Live Internet Radio'
        : (track ? [track.artist, track.album].filter(Boolean).join(' · ') : 'Pick an album or press Shuffle library');

      const artUrl = artId ? client.coverArtUrl(artId, 160) : '';
      const liveSig = radio
        ? `radio|${radio.name || ''}|${Boolean(snap.playing)}`
        : (track
          ? `track|${track.title || ''}|${track.artist || ''}|${track.album || ''}|${artId}|${Boolean(snap.playing)}`
          : 'idle');
      if (liveSig !== lastLiveSig) {
        lastLiveSig = liveSig;
        const livePayload = radio
          ? {
              title: String(radio.name || 'Live Radio'),
              artist: 'Live Internet Radio',
              album: '',
              coverUrl: '',
              playing: Boolean(snap.playing),
              isRadio: true,
              updatedAt: Date.now(),
            }
          : (track
            ? {
                title: String(track.title || 'Unknown Track'),
                artist: String(track.artist || ''),
                album: String(track.album || ''),
                coverUrl: artUrl || '',
                playing: Boolean(snap.playing),
                isRadio: false,
                updatedAt: Date.now(),
              }
            : null);
        publishLiveState(livePayload, window.localStorage, liveChannel);
      }
      updateDynamicFavicon(doc, artUrl || '', faviconState);

      const dockArt = $('dock-art');
      if (artUrl) {
        if (dockArt.dataset.artUrl !== artUrl) {
          dockArt.dataset.artUrl = artUrl;
          dockArt.innerHTML = buildArtHtml(artUrl, DEFAULT_ART_FALLBACK, { lazy: false });
        }
      } else if (dockArt.dataset.artUrl) {
        dockArt.dataset.artUrl = '';
        dockArt.innerHTML = buildArtHtml('', DEFAULT_ART_FALLBACK, { lazy: false });
      }

      // Heart in dock
      const dockHeart = $('dock-heart');
      if (dockHeart) {
        dockHeart.hidden = !track;
        syncTrackHeartOrAdd(dockHeart, track);
      }

      const playIconName = snap.playing ? 'pi-pause' : 'pi-play';
      const playingStr = String(Boolean(snap.playing));
      const playLabel = snap.playing ? 'Pause' : 'Play';
      const dockPlay = $('dock-play');
      const immPlay = $('imm-play');
      if (dockPlay) {
        dockPlay.dataset.icon = playIconName;
        dockPlay.dataset.playing = playingStr;
        dockPlay.setAttribute('aria-label', playLabel);
      }
      if (immPlay) {
        immPlay.dataset.icon = playIconName;
        immPlay.dataset.playing = playingStr;
        immPlay.setAttribute('aria-label', playLabel);
      }
      $('immersive-view')?.setAttribute('data-playing', playingStr);
      syncBufferingVisual(Boolean(snap.loading && (track || radio)));

      // Shuffle & repeat
      $('dock-shuffle').setAttribute('aria-pressed', String(snap.shuffle));
      $('imm-shuffle').setAttribute('aria-pressed', String(snap.shuffle));
      $('dock-repeat').classList.toggle('is-active', snap.repeat !== 'off');
      $('imm-repeat').classList.toggle('is-active', snap.repeat !== 'off');
      $('dock-repeat-one').hidden = snap.repeat !== 'one';
      const immRepeatOne = $('imm-repeat-one');
      if (immRepeatOne) immRepeatOne.hidden = snap.repeat !== 'one';

      // Progress, sleep pill & active lyrics
      renderPlaybackTick(snap);

      // Playback speed pill
      const speedPill = $('dock-speed-pill');
      const rate = Number(snap.playbackRate) || 1;
      if (speedPill) {
        speedPill.hidden = Math.abs(rate - 1) < 0.01;
        if (!speedPill.hidden) speedPill.textContent = `${rate.toFixed(2).replace(/\.?0+$/, '')}x`;
      }

      // Volume, quality, Signal Path status dot & queue count
      const volVal = snap.muted ? 0 : snap.volume;
      const volPct = `${Math.round(volVal * 100)}%`;
      const dockVol = $('dock-volume');
      dockVol.value = String(volVal);
      dockVol.style.setProperty('--range-pct', volPct);
      const immVol = $('imm-volume');
      if (immVol) {
        immVol.value = String(volVal);
        immVol.style.setProperty('--range-pct', volPct);
      }
      labelVolume(snap);
      const volIconName = snap.muted || snap.volume === 0 ? 'pi-volume-mute' : 'pi-volume';
      const dockMute = $('dock-mute');
      if (dockMute.dataset.icon !== volIconName) {
        dockMute.dataset.icon = volIconName;
        dockMute.innerHTML = `<svg class="ic"><use href="#${volIconName}"/></svg>`;
      }
      const qLabel = snap.quality?.shortLabel || 'Original';
      const dockQualityLabel = $('dock-quality-label');
      if (dockQualityLabel) dockQualityLabel.textContent = qLabel;
      else $('dock-quality').textContent = qLabel;
      const immQuality = $('imm-quality');
      if (immQuality) immQuality.textContent = qLabel;

      const spDot = $('dock-signal-dot');
      const showSpDot = Boolean(prefs?.getDevice?.().showSignalPath !== false && track && snap.signalPath?.status && snap.signalPath.status !== 'idle');
      if (spDot) {
        spDot.hidden = !showSpDot;
        spDot.className = `sp-dot${showSpDot ? ` is-${snap.signalPath.status}` : ''}`;
      }

      const qBadge = $('dock-queue-count');
      const queueCount = snap.remote ? (Number(snap.queueTotal) || snap.queue.length) : snap.queue.length;
      qBadge.hidden = queueCount === 0;
      qBadge.textContent = String(queueCount);

      // Update active row highlight & live equalizer bars only when track or playing state changes
      const rowSig = `${track?.id || ''}:${snap.playing ? 1 : 0}`;
      if (rowSig !== ui.lastRowPlayingSig) {
        ui.lastRowPlayingSig = rowSig;
        syncTrackRowIndicators(track, snap.playing);
      }

      // Immersive view updates
      const immTitleText = radio ? radio.name : (track ? track.title : 'Nothing playing');
      if ($('imm-title').textContent !== immTitleText) {
        $('imm-title').textContent = immTitleText;
        if (!$('immersive-view').hidden) window.requestAnimationFrame(() => fitTitles($('immersive-view')));
      }
      const immArtist = $('imm-artist');
      if (immArtist) {
        immArtist.textContent = radio ? 'Live Internet Radio' : (track ? [track.artist, track.album].filter(Boolean).join(' · ') : '');
        const artistId = !radio && track?.artistId ? String(track.artistId) : '';
        immArtist.dataset.artistId = artistId;
        immArtist.classList.toggle('is-link', Boolean(artistId));
        if (artistId) {
          immArtist.setAttribute('role', 'button');
          immArtist.setAttribute('tabindex', '0');
        } else {
          immArtist.removeAttribute('role');
          immArtist.removeAttribute('tabindex');
        }
      }
      const codec = formatCodecBadge(track, snap.streamSpec);
      const immCodec = $('imm-codec-badge');
      immCodec.hidden = !codec;
      immCodec.textContent = codec ? `${snap.signalPath?.statusLabel ? `${snap.signalPath.statusLabel} · ` : ''}${codec}` : '';

      const immArt = $('imm-art');
      const immBgArt = $('imm-bg-art');
      const bigArtUrl = artId ? client.coverArtUrl(artId, 600) : '';
      // Now Playing's backdrop is the cover's normalized light (CSS), never the blurred cover
      if (bigArtUrl && immArt.dataset.artUrl !== bigArtUrl) {
        immArt.dataset.artUrl = bigArtUrl;
        immArt.innerHTML = buildArtHtml(bigArtUrl, DEFAULT_ART_FALLBACK, { lazy: false });
      } else if (!bigArtUrl && immArt.dataset.artUrl) {
        immArt.dataset.artUrl = '';
        immArt.innerHTML = buildArtHtml('', DEFAULT_ART_FALLBACK, { lazy: false });
        if (immBgArt) immBgArt.classList.remove('has-art');
      }

      // Only rebuild immersive heart & star rating DOM when track or rating actually changed
      syncTrackHeartOrAdd($('imm-heart'), track);
      const immMore = $('imm-more');
      if (immMore) {
        const hideMore = Boolean(radio || !track);
        immMore.hidden = hideMore;
        if (hideMore && typeof isTrackMenuOpen === 'function' && isTrackMenuOpen() && trackMenuState?.triggerEl === immMore) {
          closeTrackMenu();
        }
      }
      const ratingSig = track ? `${track.id}:${track.userRating || 0}` : '';
      if (ratingSig !== ui.lastRatingSig) {
        ui.lastRatingSig = ratingSig;
        if (track) {
          $('imm-rating').innerHTML = renderStarButtons(track.id, track.userRating);
        } else {
          $('imm-rating').innerHTML = '';
        }
      }

      // Sync lyrics fetch when track changes
      if (track && track.id !== ui.lyricsSongId) {
        loadLyricsForTrack(track.id);
      } else if (!track && ui.lyricsSongId) {
        ui.lyricsSongId = '';
        ui.lyrics = { synced: false, lines: [] };
        renderLyricsPanel();
      }

      const rs = !snap.activeRadio ? snap.radioSession : null;
      syncQueueRadioBar(snap);
      if (!(rs && ui.supportsRadioDiscovery) && $('radio-mix-popover') && !$('radio-mix-popover').hidden) {
        setRadioMixPopoverOpen(false);
      } else if (rs && $('radio-mix-popover') && !$('radio-mix-popover').hidden) {
        renderRadioMixPopoverContent(snap);
      }

      const queueSig = `${ui.queueTab}:${snap.index}:${snap.queue.length}:${snap.history?.length || 0}:${rs?.id || 0}:${rs?.effectivePercent ?? ''}:${ui.supportsRadioDiscovery}:${Boolean(snap.radioRetuning)}:${snap.queue.map(t => t.id).join(',')}`;
      if (queueSig !== ui.lastQueueSig) {
        ui.lastQueueSig = queueSig;
        if (isOverlayActive($('queue-drawer-backdrop'))) renderQueueList($('queue-drawer-list'), snap);
        if (isOverlayActive($('immersive-view')) && ui.immTab === 'queue') renderQueueList($('imm-queue-panel'), snap, true);
      }
    }

    async function loadLyricsForTrack(songId) {
      ui.lyricsSongId = songId;
      ui.activeLyricIdx = -1;
      ui.lyrics = { synced: false, lines: [] };
      $('imm-lyrics-panel').innerHTML = '<div class="lyrics-empty is-loading"><span class="sr-only">Loading lyrics</span></div>';
      const structured = await client.getLyricsBySongId(songId).catch(() => []);
      if (ui.lyricsSongId !== songId) return;
      ui.lyrics = root.OctoPlayerEngine.normalizeStructuredLyrics(structured);
      // A server with no lyrics can still answer one line holding an empty JSON list ("[]");
      // that is not a lyric, so it counts as none.
      if (ui.lyrics.lines.every(l => /^\s*\[\s*\]\s*$/.test(String(l.text || '')) && !(l.words && l.words.length))) {
        ui.lyrics = { synced: false, lines: [] };
      }
      renderLyricsPanel();
    }

    function renderLyricsPanel() {
      const panel = $('imm-lyrics-panel');
      if (!ui.lyrics.lines.length) {
        panel.innerHTML = `
          <div class="lyrics-empty">
            <svg class="ic" aria-hidden="true"><use href="#pi-lyrics"/></svg>
            <span>No lyrics for this song</span>
            <small>Lyrics show here when the file carries them or a lyrics file sits beside it.</small>
          </div>`;
        return;
      }
      panel.innerHTML = ui.lyrics.lines.map((line, i) => {
        const body = Array.isArray(line.words) && line.words.length > 0
          ? line.words.map((w, wi) => `<span class="lyric-word" data-word-idx="${wi}" data-word-time="${w.time}">${esc(w.text)}</span>`).join(' ')
          : esc(line.text || '♪');
        return `<div class="lyric-line${ui.lyrics.synced ? ' is-synced' : ''}" data-lyric-idx="${i}"${line.time !== null ? ` data-lyric-time="${line.time}"` : ''}>${body}</div>`;
      }).join('');
    }

    function highlightActiveLyric(idx) {
      const panel = $('imm-lyrics-panel');
      if (!panel) return;
      panel.querySelectorAll('.lyric-line.is-active').forEach(el => el.classList.remove('is-active'));
      if (idx < 0) return;
      const active = panel.querySelector(`.lyric-line[data-lyric-idx="${idx}"]`);
      if (!active) return;
      active.classList.add('is-active');
      if (prefs?.getUser?.().lyricsAutoScroll === false) return;
      // Scroll ONLY inside .imm-right so mobile's outer .immersive container never pushes #imm-close off-screen.
      if ($('immersive-view').hidden || ui.immTab !== 'lyrics') return;
      const scroller = panel.closest('.imm-right') || panel;
      if (typeof scroller.scrollTo === 'function' && scroller.scrollHeight > scroller.clientHeight + 8) {
        const targetTop = active.offsetTop - (scroller.clientHeight / 2) + (active.clientHeight / 2);
        scroller.scrollTo({ top: Math.max(0, targetTop), behavior: 'smooth' });
      }
    }

    function highlightActiveWords(lineIdx, curSec) {
      if (lineIdx < 0) return;
      const line = ui.lyrics.lines[lineIdx];
      if (!line || !Array.isArray(line.words) || !line.words.length) return;
      const lineEl = $('imm-lyrics-panel')?.querySelector(`.lyric-line[data-lyric-idx="${lineIdx}"]`);
      if (!lineEl) return;
      lineEl.querySelectorAll('.lyric-word').forEach(wEl => {
        const wt = Number(wEl.dataset.wordTime || 0);
        wEl.classList.toggle('is-spoken', wt <= curSec + 0.08);
      });
    }

    function syncQueueRadioBar(snap) {
      const rs = snap && !snap.activeRadio ? snap.radioSession : null;
      const bar = $('queue-radio-mix-bar');
      const pill = $('queue-radio-mix-pill');
      const label = $('queue-radio-mix-label');
      if (!bar || !pill || !label) return;
      const show = Boolean(rs && ui.supportsRadioDiscovery && ui.queueTab === 'upnext');
      bar.hidden = !show;
      if (show) {
        const mix = root.OctoRadioMix;
        const modeText = mix ? mix.radioDiscoveryLabel(rs.effectivePercent) : `${rs.effectivePercent}%`;
        label.textContent = `Radio mix · ${modeText} (${rs.effectivePercent}%)`;
        pill.classList.toggle('is-retuning', Boolean(snap.radioRetuning));
      }
    }

    function renderQueueList(container, snap, forceUpNext = false) {
      if (ui.queueDrags?.get(container)?.isDragging()) return;
      const showHistory = !forceUpNext && ui.queueTab === 'history';
      if (!forceUpNext) {
        const titleEl = $('queue-drawer-title');
        const on = snap.remote ? ` on ${snap.deviceName || 'the other device'}` : '';
        if (titleEl) titleEl.textContent = showHistory ? `Recently Played${on}` : `Up Next${on}`;
        const saveBtn = $('queue-save-btn');
        if (saveBtn) saveBtn.hidden = showHistory;
        const total = snap.remote ? (Number(snap.queueTotal) || snap.queue.length) : snap.queue.length;
        const subText = showHistory
          ? (snap.remote ? `History stays on ${snap.deviceName || 'the other device'}` : `${(snap.history || []).length} recently played`)
          : `${total} ${total === 1 ? 'track' : 'tracks'} in queue`;
        $('queue-drawer-sub').textContent = subText;
        const autoRadioBox = $('queue-autoradio-toggle');
        if (autoRadioBox) autoRadioBox.checked = prefs?.getUser?.().autoRadio !== false;
        syncQueueRadioBar(snap);
      }

      if (showHistory) {
        const hist = snap.history || [];
        if (!hist.length) {
          container.innerHTML = '<div class="state-card"><h3>No session history yet</h3><p>Tracks you finish or skip appear here for quick replay.</p></div>';
          return;
        }
        container.innerHTML = hist.map((t, i) => `
          <div class="q-item" data-h-play="${i}" data-q-song="${esc(t.id)}" tabindex="0" role="button">
            <div class="track-thumb">${artImgTag(t.coverArt || t.albumId || t.id, 96)}</div>
            <div class="q-item-meta">
              <div class="q-item-title">${esc(t.title)}</div>
              <div class="q-item-sub">${esc([t.artist, t.album].filter(Boolean).join(' · '))}</div>
            </div>
            <span class="time-label">${esc(fmtTime(t.duration))}</span>
          </div>`).join('');
        return;
      }

      if (!snap.queue.length) {
        container.innerHTML = '<div class="state-card"><h3>Queue is empty</h3><p>Start an album, playlist, or press Shuffle library.</p></div>';
        return;
      }
      const rs = !snap.activeRadio ? snap.radioSession : null;
      const immBarHtml = forceUpNext && rs && ui.supportsRadioDiscovery ? (() => {
        const mix = root.OctoRadioMix;
        const modeText = mix ? mix.radioDiscoveryLabel(rs.effectivePercent) : `${rs.effectivePercent}%`;
        return `
          <div class="imm-radio-mix-bar">
            <button type="button" class="radio-mix-pill${snap.radioRetuning ? ' is-retuning' : ''}" id="imm-radio-mix-pill" data-open-radio-mix="imm" aria-haspopup="dialog" aria-expanded="${!$('radio-mix-popover')?.hidden}" aria-controls="radio-mix-popover" title="Tune radio discovery">
              <svg class="ic" aria-hidden="true"><use href="#pi-radio"/></svg>
              <span>Radio mix · ${esc(modeText)} (${rs.effectivePercent}%)</span>
            </button>
          </div>`;
      })() : '';
      container.innerHTML = immBarHtml + snap.queue.map((t, i) => `
        <div class="q-item${i === snap.index ? ' is-current' : ''}" data-q-jump="${i}" data-q-song="${esc(t.id)}" tabindex="0" role="button">
          <div class="track-thumb">${artImgTag(t.coverArt || t.albumId || t.id, 96)}</div>
          <div class="q-item-meta">
            <div class="q-item-title">${esc(t.title)}${t.autoRadio ? '<span class="q-autoradio-tag">Radio</span>' : ''}</div>
            <div class="q-item-sub"><span class="track-sub-len">${esc(fmtTime(t.duration))} · </span>${esc([t.artist, t.album].filter(Boolean).join(' · '))}</div>
          </div>
          <span class="time-label">${esc(fmtTime(t.duration))}</span>
          <span class="icon-btn-sm q-grip" data-q-drag aria-hidden="true"><svg class="ic"><use href="#pi-grip"/></svg></span>
          <button type="button" class="icon-btn-sm q-menu" data-q-menu="${i}" aria-haspopup="menu" aria-label="More actions for ${esc(t.title)}" title="More actions"><svg class="ic"><use href="#pi-dots"/></svg></button>
          <div class="q-reorder-btns">
            <button type="button" class="icon-btn-sm" data-q-up="${i}" ${i === 0 ? 'disabled' : ''} aria-label="Move up" title="Move up (Alt+Up)">
              <svg class="ic"><use href="#pi-chev-up"/></svg>
            </button>
            <button type="button" class="icon-btn-sm" data-q-down="${i}" ${i === snap.queue.length - 1 ? 'disabled' : ''} aria-label="Move down" title="Move down (Alt+Down)">
              <svg class="ic"><use href="#pi-chev-down"/></svg>
            </button>
          </div>
          <button type="button" class="icon-btn-sm" data-q-remove="${i}" aria-label="Remove from queue" title="Remove">
            <svg class="ic"><use href="#pi-close"/></svg>
          </button>
        </div>`).join('');
    }

    // ── Reusable Renderers ────────────────────────────────────────────
    function albumCardHtml(album) {
      if (typeof ui !== 'undefined' && ui?.stageAlbums instanceof Map && album?.id !== undefined && album?.id !== null) {
        ui.stageAlbums.set(String(album.id), album);
      }
      const art = artImgTag(album.coverArt || album.id, 360);
      const sub = [album.artist, album.year ? String(album.year) : ''].filter(Boolean).join(' · ');
      const albumName = album.name || album.title || '';
      const albumArtist = album.artist || '';
      const showAdd = albumNeedsLibraryAdd(album);
      const addEntry = showAdd ? findAlbumAcquisition(album.id, albumName, albumArtist) : null;
      const addPhase = addEntry?.phase || 'none';
      const addLabel = addPhase === 'none'
        ? `Add ${albumName || 'album'} to library`
        : phaseLabel(addEntry);
      const addCls = addPhase !== 'none'
        ? ` is-${addPhase}${isInFlightPhase(addPhase) ? ' is-busy' : ''}`
        : '';
      const addSig = `card:${addPhase}:${addEntry?.progress ?? ''}:${addEntry?.error ?? ''}`;
      const addBtnHtml = showAdd
        ? `<button type="button" class="album-card-add${addCls}" data-add-library-album="${esc(album.id)}" data-album-name="${esc(albumName)}" data-album-artist="${esc(albumArtist)}" data-render-sig="${esc(addSig)}" aria-label="${esc(addLabel)}" title="${esc(addLabel)}">${renderAddButtonInner(addEntry, 16)}</button>`
        : '';
      return `
        <article class="album-card" data-open-album="${esc(album.id)}" tabindex="0" role="button">
          <div class="album-art-box">
            ${art}
            <span class="album-art-scrim" aria-hidden="true"></span>
            ${addBtnHtml}
            <button type="button" class="card-more-btn" data-card-menu="album" data-card-id="${esc(album.id)}" aria-label="More actions for ${esc(albumName || 'album')}" title="More actions">
              <svg class="ic" aria-hidden="true"><use href="#pi-dots"/></svg>
            </button>
            <button type="button" class="album-card-play" data-play-album="${esc(album.id)}" aria-label="Play ${esc(album.name || album.title)}">
              <svg class="ic"><use href="#pi-play"/></svg>
            </button>
          </div>
          <div class="album-card-title">${esc(album.name || album.title || 'Untitled Album')}</div>
          <div class="album-card-sub">${esc(sub || 'Unknown artist')}</div>
        </article>`;
    }

    function artistCardHtml(artist, { showAlbumCount = true } = {}) {
      if (typeof ui !== 'undefined' && ui?.stageArtists instanceof Map && artist?.id !== undefined && artist?.id !== null) {
        ui.stageArtists.set(String(artist.id), artist);
      }
      const count = Number(artist.albumCount || 0);
      return `
        <article class="artist-card" data-open-artist="${esc(artist.id)}" tabindex="0" role="button">
          <div class="artist-media">
            <div class="artist-avatar">${artImgTag(artist.coverArt, 240, esc(initials(artist.name)))}</div>
            <div class="card-action-strip artist-card-actions">
              <button type="button" class="card-more-btn" data-card-menu="artist" data-card-id="${esc(artist.id)}" aria-label="More actions for ${esc(artist.name)}" title="More actions">
                <svg class="ic" aria-hidden="true"><use href="#pi-dots"/></svg>
              </button>
              <button type="button" class="album-card-play artist-card-play" data-play-artist="${esc(artist.id)}" aria-label="Play ${esc(artist.name)}" title="Play ${esc(artist.name)}">
                <svg class="ic" aria-hidden="true"><use href="#pi-play"/></svg>
              </button>
            </div>
          </div>
          <div class="album-card-title">${esc(artist.name)}</div>
          ${showAlbumCount && artist.albumCount !== undefined ? `<div class="album-card-sub">${esc(count)} ${count === 1 ? 'album' : 'albums'}</div>` : ''}
        </article>`;
    }

    function pageMoreHtml() {
      return '<button type="button" class="icon-btn phone-act" data-page-more aria-haspopup="menu" aria-expanded="false" aria-label="More actions" title="More actions"><svg class="ic" aria-hidden="true"><use href="#pi-dots"/></svg></button>';
    }

    function detailHeartIcon(on) {
      return `<svg class="ic" aria-hidden="true"><use href="#${on ? 'pi-heart-fill' : 'pi-heart'}"/></svg>`;
    }

    function detailHeartHtml(kind, item) {
      const on = Boolean(item.starred);
      return `<button type="button" class="icon-btn phone-act" data-detail-heart="${kind}" aria-pressed="${on}" aria-label="Favorite" title="Favorite">${detailHeartIcon(on)}</button>`;
    }

    function trackRowHtml(song, idx, { showThumb = false, showNumber = true, hideAlbum = false, useListIndex = false, albumArtist = '', showColumns = false } = {}) {
      if (typeof ui !== 'undefined' && ui?.stageTracks instanceof Map && song?.id !== undefined && song?.id !== null) {
        ui.stageTracks.set(String(song.id), song);
      }
      const snap = engine.getSnapshot();
      const playingId = snap.track?.id;
      const isPlaying = playingId === song.id;
      const loved = Boolean(song.starred);
      const sameArtist = albumArtist && String(song.artist || '').trim().toLowerCase() === String(albumArtist).trim().toLowerCase();
      const sub = showColumns
        ? (song.artist || '')
        : (hideAlbum
          ? (sameArtist ? '' : (song.artist || ''))
          : [song.artist, song.album].filter(Boolean).join(' · '));
      const fmtTag = showColumns && song.suffix
        ? `<span class="track-fmt-badge badge-format">${esc(String(song.suffix).toUpperCase())}</span>`
        : '';
      const mobileAlbum = showColumns && song.album
        ? `<span class="track-sub-album">${sub ? ' · ' : ''}${esc(song.album)}</span>`
        : '';
      const albumCell = showColumns
        ? `<div class="track-album-col">${song.album
            ? (song.albumId
              ? `<button type="button" class="track-album-link" data-open-album="${esc(song.albumId)}">${esc(song.album)}</button>`
              : `<span class="track-album-text">${esc(song.album)}</span>`)
            : ''}</div>`
        : '';
      const playsCount = Number(song.playCount) || 0;
      const playsCell = showColumns
        ? `<span class="track-plays">${playsCount > 0 ? esc(playsCount.toLocaleString('en-US')) : ''}</span>`
        : '';
      const rawNum = useListIndex ? String(idx + 1) : String(song.track || (idx + 1));
      const numCell = isPlaying
        ? '<span class="eq-bars" aria-label="Playing"><i></i><i></i><i></i></span>'
        : esc(rawNum);
      const isExtSong = isExternalLive(song);
      const songAcq = isExtSong ? (acq.phases.get(String(song.id || '')) || null) : null;
      const songPhase = songAcq?.phase || 'none';
      const songAddTitle = songPhase === 'none' ? 'Not in your library. Click to add it' : phaseLabel(songAcq);
      const songAddCls = songPhase !== 'none'
        ? ` is-${songPhase}${isInFlightPhase(songPhase) ? ' is-busy' : ''}`
        : '';
      const songAddSig = `row:${songPhase}:${songAcq?.progress ?? ''}:${songAcq?.error ?? ''}`;
      const starTargetId = resolveLandedSongId(song.id);
      const subLength = isExtSong && Number(song.duration) > 0 ? fmtTime(song.duration) : '';
      const hasSub = Boolean(sub || mobileAlbum);
      const lovedMark = '<svg class="ic track-loved" role="img" aria-label="Favorite"><use href="#pi-heart-fill"/></svg>';
      const primaryActionBtn = isExtSong
        ? `<button type="button" class="icon-btn-sm add-lib-btn${songAddCls}" data-add-library-song="${esc(song.id)}" data-song-title="${esc(song.title || '')}" data-render-sig="${esc(songAddSig)}" aria-label="${esc(songAddTitle)}" title="${esc(songAddTitle)}">${renderAddButtonInner(songAcq, 16)}</button>`
        : `<button type="button" class="icon-btn-sm${loved ? ' is-active' : ''}" data-toggle-star="${esc(starTargetId)}" aria-pressed="${loved}" aria-label="Love track" title="Love">
              <svg class="ic"><use href="#${loved ? 'pi-heart-fill' : 'pi-heart'}"/></svg>
            </button>`;
      return `
        <div class="track-row${showThumb ? ' has-thumb' : ''}${showColumns ? ' has-cols' : ''}${loved ? ' is-loved' : ''}${isPlaying ? ' is-playing' : ''}${isPlaying && !snap.playing ? ' is-paused' : ''}" data-song-id="${esc(song.id)}" data-song-idx="${idx}" tabindex="0" role="button">
          ${showNumber ? `<span class="track-num" data-track-num="${esc(rawNum)}">${numCell}</span>` : ''}
          ${showThumb ? `<div class="track-thumb">${artImgTag(song.coverArt || song.albumId || song.id, 96)}</div>` : ''}
          <div class="track-main">
            <div class="track-title">${esc(song.title || 'Untitled')}${fmtTag}${hasSub ? '' : lovedMark}</div>
            ${hasSub || subLength ? `<div class="track-sub${hasSub ? '' : ' is-phone-only'}">${hasSub ? lovedMark : ''}${subLength ? `<span class="track-sub-len">${esc(subLength)}${hasSub ? ' · ' : ''}</span>` : ''}${esc(sub)}${mobileAlbum}</div>` : ''}
          </div>
          ${albumCell}
          ${playsCell}
          <div class="track-tools">
            <div class="star-rating">${renderStarButtons(song.id, song.userRating)}</div>
            ${primaryActionBtn}
            <button type="button" class="icon-btn-sm" data-add-to-pl="${esc(song.id)}" aria-label="Add to playlist" title="Add to playlist">
              <svg class="ic"><use href="#pi-playlist-add"/></svg>
            </button>
            <button type="button" class="icon-btn-sm" data-play-next="${idx}" aria-label="Play next" title="Play next">
              <svg class="ic"><use href="#pi-queue"/></svg>
            </button>
            <button type="button" class="icon-btn-sm track-more-btn" data-track-menu="${idx}" aria-haspopup="menu" aria-label="More actions" title="More actions">
              <svg class="ic"><use href="#pi-dots"/></svg>
            </button>
          </div>
          <span class="track-dur">${esc(fmtTime(song.duration))}</span>
        </div>`;
    }

    const LIBRARY_VIEWS = ['songs', 'albums', 'artists', 'genres', 'playlists', 'wanted', 'attention', 'trash', 'smart'];
    const MANAGE_ONLY = new Set(['wanted', 'attention', 'trash']);
    function setNavActive(viewName) {
      doc.querySelectorAll('.sidebar-pl-btn.active').forEach(b => {
        b.classList.remove('active');
        b.removeAttribute('aria-current');
      });
      if (viewName !== 'playlist') ui.activePlaylistId = '';
      const settingsBtn = $('btn-topbar-settings');
      const isSettings = viewName === 'settings';
      if (settingsBtn) {
        settingsBtn.classList.toggle('active', isSettings);
        if (isSettings) settingsBtn.setAttribute('aria-current', 'page');
        else settingsBtn.removeAttribute('aria-current');
      }
      if (viewName === 'search' || isSettings || viewName === 'playlist') {
        doc.querySelectorAll('.nav-item, .mobile-tab').forEach(btn => {
          btn.classList.remove('active');
          btn.removeAttribute('aria-current');
        });
        syncNavThumb();
        return;
      }
      const mapped = viewName === 'album'
        ? 'albums'
        : (viewName === 'artist'
          ? 'artists'
          : (viewName === 'genre'
            ? 'genres'
            : (viewName === 'smart' ? 'playlists' : viewName)));
      const topLevel = ['home', ...LIBRARY_VIEWS, 'favorites', 'recent', 'explore'].includes(mapped)
        ? mapped : ui.view;
      const inLibrary = LIBRARY_VIEWS.includes(topLevel);
      doc.querySelectorAll('.nav-item').forEach(btn => {
        const on = btn.dataset.view === topLevel;
        btn.classList.toggle('active', on);
        if (on) btn.setAttribute('aria-current', 'page');
        else btn.removeAttribute('aria-current');
      });
      doc.querySelectorAll('.mobile-tab').forEach(btn => {
        const on = btn.dataset.view === topLevel || (inLibrary && btn.dataset.group === 'library');
        btn.classList.toggle('active', on);
        if (on) btn.setAttribute('aria-current', 'page');
        else btn.removeAttribute('aria-current');
      });
      syncNavThumb();
    }

    // Library's tabs. With an Octo server Songs leads. Wanted joins for everyone signed in once
    // its view is in this player, in both modes (getting music works with Navidrome too); Needs
    // attention joins for admins in Octo mode once its view is. On phones a long row turns into
    // one select.
    function libraryTabs(active) {
      const caps = manage && capabilities ? capabilities.current() : null;
      const octo = Boolean(caps?.octoMode);
      const tabs = [['songs', 'Songs'], ['albums', 'Albums'], ['artists', 'Artists'], ['playlists', 'Playlists']];
      if (wantedOffered(caps)) tabs.push(['wanted', 'Wanted']);
      if (octo && caps.canManage && manage.hasView('attention')) tabs.push(['attention', 'Needs attention']);
      const on = active === 'trash' ? 'attention' : active;
      const count = key => {
        if (key !== 'attention') return '';
        const n = manage.tabCount('attention');
        return ` <span class="lib-tab-count">${n ? esc(n.toLocaleString('en-US')) : ''}</span>`;
      };
      const many = tabs.length > 4;
      const select = many
        ? `<label class="lib-tab-select"><span class="sr-only">Library</span><select class="sort-select" data-lib-select>${tabs.map(([key, label]) => (
          `<option value="${key}"${key === on ? ' selected' : ''}>${label}</option>`
        )).join('')}</select></label>`
        : '';
      return `<nav class="lib-tabs${many ? ' has-select' : ''}" aria-label="Library">${tabs.map(([key, label]) => (
        `<button type="button" class="lib-tab${key === on ? ' active' : ''}" data-lib-view="${key}"${key === on ? ' aria-current="page"' : ''}>${label}${count(key)}</button>`
      )).join('')}${select}</nav>`;
    }

    // Wanted shows when the server offers it (octoWanted, in both modes) and its view is in
    // this player. Songs, Needs attention and Trash stay Octo mode only.
    function wantedOffered(caps) {
      if (!manage || !caps || caps.state !== 'ok' || !manage.hasView('wanted')) return false;
      return caps.hasWanted === true;
    }

    function syncSidebarManageItems() {
      const caps = manage && capabilities ? capabilities.current() : null;
      const octo = Boolean(caps?.octoMode);
      const attBtn = $('sidebar-nav-attention');
      if (attBtn) {
        const showAtt = Boolean(octo && caps?.canManage && manage?.hasView?.('attention'));
        attBtn.hidden = !showAtt;
        const badge = $('sidebar-attention-badge');
        if (badge) {
          const n = showAtt ? (manage?.tabCount?.('attention') || 0) : 0;
          badge.textContent = n ? n.toLocaleString('en-US') : '';
        }
      }
      const trashBtn = $('sidebar-nav-trash');
      if (trashBtn) {
        const showTrash = Boolean(octo && caps?.canManage && (manage?.hasView?.('trash') || manage?.hasView?.('attention')));
        trashBtn.hidden = !showTrash;
      }
      const wantBtn = $('sidebar-nav-wanted');
      if (wantBtn) {
        const showWant = Boolean(wantedOffered(caps));
        wantBtn.hidden = !showWant;
      }
      syncNavThumb(true);
    }

    function refreshLibraryTabs() {
      doc.querySelectorAll('.lib-tabs').forEach(nav => {
        const active = nav.querySelector('.lib-tab.active')?.dataset.libView || '';
        nav.outerHTML = libraryTabs(active);
      });
      syncSidebarManageItems();
    }

    const PLAYER_UPGRADE_DISMISS_KEY = 'octo.player.dismissMoveToOcto';
    const OCTO_TOOLS_HINT_DISMISS_KEY = 'octo.player.dismissOctoToolsHint';

    function isPlayerUpgradeDismissed() {
      try {
        return window.localStorage?.getItem(PLAYER_UPGRADE_DISMISS_KEY) === '1';
      } catch (_) {
        return false;
      }
    }

    function isOctoToolsHintDismissed() {
      try {
        return window.localStorage?.getItem(OCTO_TOOLS_HINT_DISMISS_KEY) === '1';
      } catch (_) {
        return false;
      }
    }

    function shouldShowOctoToolsBanner() {
      const caps = capabilities?.current?.();
      return Boolean(
        caps &&
        caps.state === 'ok' &&
        caps.octoMode &&
        caps.canManage &&
        !isOctoToolsHintDismissed()
      );
    }

    function renderOctoToolsBannerMarkup() {
      return `
        <aside class="octo-tools-banner" aria-label="Octo built-in library tools">
          <div class="octo-tools-banner-left">
            <span class="octo-tools-banner-emblem" aria-hidden="true">
              <img src="/Assets/octo_logo.png" alt="" class="octo-upgrade-logo" />
            </span>
            <div class="octo-tools-banner-copy">
              <strong class="octo-tools-banner-title">Octo built-in library tools are unlocked</strong>
              <span class="octo-tools-banner-sub">Right-click any song or album, or click ··· to edit tags, fix covers, look up metadata, and manage files.</span>
            </div>
          </div>
          <div class="octo-tools-banner-actions">
            <a class="btn btn-sm btn-primary octo-tools-banner-cta" href="#/songs">Browse songs</a>
            <a class="btn btn-sm btn-ghost octo-tools-banner-cta" href="#/attention">Needs attention</a>
            <button type="button" class="octo-upgrade-dismiss is-inline" data-dismiss-octo-tools aria-label="Dismiss Octo library tools banner" title="Dismiss">
              <svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg>
            </button>
          </div>
        </aside>`;
    }

    function shouldShowUpgradePromo() {
      const caps = capabilities?.current?.();
      return Boolean(
        caps &&
        caps.state === 'ok' &&
        !caps.octoMode &&
        ui.userProfile?.adminRole !== false &&
        !isPlayerUpgradeDismissed()
      );
    }

    function renderUpgradePromoMarkup(variant) {
      if (variant === 'compact') {
        return `
          <aside class="octo-upgrade-strip" aria-label="Move to Octo built-in server">
            <div class="octo-upgrade-strip-left">
              <span class="octo-upgrade-strip-emblem" aria-hidden="true">
                <img src="/Assets/octo_logo.png" alt="" class="octo-upgrade-logo" />
              </span>
              <div class="octo-upgrade-strip-copy">
                <strong class="octo-upgrade-strip-title">Want to edit tags, fix covers, and manage this library directly?</strong>
                <span class="octo-upgrade-strip-sub">Switch to Octo's built-in server to unlock power tools and drop the second server.</span>
              </div>
            </div>
            <div class="octo-upgrade-strip-right">
              <a class="btn btn-primary octo-upgrade-strip-cta" href="${esc(adminHref('/admin#migration'))}">Move to Octo</a>
              <button type="button" class="octo-upgrade-dismiss is-inline" data-dismiss-upgrade aria-label="Dismiss Move to Octo banner" title="Dismiss">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
              </button>
            </div>
          </aside>`;
      }
      return `
        <aside class="octo-upgrade-card" aria-label="Move to Octo built-in server">
          <button type="button" class="octo-upgrade-dismiss" data-dismiss-upgrade aria-label="Dismiss Move to Octo card" title="Dismiss">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
          </button>
          <div class="octo-upgrade-main">
            <div class="octo-upgrade-emblem" aria-hidden="true">
              <img src="/Assets/octo_logo.png" alt="" class="octo-upgrade-logo" />
            </div>
            <div class="octo-upgrade-copy">
              <span class="octo-upgrade-kicker">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/></svg>
                <span>All-in-one server</span>
              </span>
              <h2 class="octo-upgrade-title">Unlock full library control in Octo</h2>
              <p class="octo-upgrade-desc">Run Octo as your only music server to edit tags and covers right here, catch issues in Needs attention, build smart playlists, and drop the second server. Playlists, favorites, ratings, and play history move over read-only.</p>
              <div class="octo-upgrade-chips">
                <span class="octo-upgrade-chip">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 20h9"/><path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4Z"/></svg>
                  <span>Edit tags &amp; art</span>
                </span>
                <span class="octo-upgrade-chip">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3l1.9 5.8H20l-4.9 3.6 1.9 5.8L12 14.6 7 18.2l1.9-5.8L4 8.8h6.1z"/></svg>
                  <span>Needs attention</span>
                </span>
                <span class="octo-upgrade-chip">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="8" y1="6" x2="21" y2="6"/><line x1="8" y1="12" x2="21" y2="12"/><line x1="8" y1="18" x2="21" y2="18"/><circle cx="3.5" cy="6" r="1.5"/><circle cx="3.5" cy="12" r="1.5"/><circle cx="3.5" cy="18" r="1.5"/></svg>
                  <span>Smart playlists</span>
                </span>
                <span class="octo-upgrade-chip">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="4" width="18" height="7" rx="2"/><rect x="3" y="13" width="18" height="7" rx="2"/><circle cx="7" cy="7.5" r="1"/><circle cx="7" cy="16.5" r="1"/></svg>
                  <span>One server</span>
                </span>
              </div>
            </div>
          </div>
          <div class="octo-upgrade-actions">
            <a class="btn btn-primary octo-upgrade-cta" href="${esc(adminHref('/admin#migration'))}">
              <span>Move to Octo</span>
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="5" y1="12" x2="19" y2="12"/><polyline points="12 5 19 12 12 19"/></svg>
            </a>
            <span class="octo-upgrade-trust">Read-only on your source</span>
          </div>
        </aside>`;
    }

    function syncUpgradePromo() {
      const slot = $('octo-upgrade-slot');
      if (!slot) return;
      if (shouldShowUpgradePromo()) {
        const variant = slot.dataset?.upgradeVariant || 'home';
        slot.innerHTML = renderUpgradePromoMarkup(variant);
        slot.hidden = false;
        return;
      }
      if (typeof shouldShowOctoToolsBanner === 'function' && shouldShowOctoToolsBanner()) {
        slot.innerHTML = renderOctoToolsBannerMarkup();
        slot.hidden = false;
        return;
      }
      slot.innerHTML = '';
      slot.hidden = true;
    }

    function syncManageChrome() {
      refreshLibraryTabs();
      syncUpgradePromo();
    }

    // ── Library tools (Octo mode) ─────────────────────────────────────
    function routeHash(route) {
      const base = route.name === 'attention' && route.kind
        ? `#/attention/${encodeURIComponent(route.kind)}`
        : `#/${route.name}`;
      return route.state ? `${base}?s=${route.state}` : base;
    }

    function showToolsCard(route, updateHash, title, body, action = '') {
      ++ui.viewNonce;
      if (typeof beginViewLoad === 'function') beginViewLoad();
      ui.view = route.name;
      if (updateHash) pushHash(routeHash(route));
      setNavActive(route.name);
      $('main-stage').innerHTML = `
        <header class="page-head">
          <h1>Library</h1>
          ${libraryTabs(route.name)}
        </header>
        ${stateCard(title, body, { icon: 'pi-sliders', action })}`;
    }

    // Decides whether the library tools draw this route. Albums and Artists keep the classic
    // pages with Navidrome; Songs, Wanted, Needs attention and Trash say why they can't open.
    function manageTakesRoute(route, { updateHash = true } = {}) {
      const core = root.OctoManageCore;
      if (!manage || !capabilities || !core) {
        if (!MANAGE_ONLY.has(route.name)) return false;
        showToolsCard(route, updateHash, "Library tools didn't load", 'Reload the page to try again.');
        return true;
      }
      if (capabilities.status() === 'loading') {
        const nonce = ++ui.viewNonce;
        if (typeof beginViewLoad === 'function') beginViewLoad();
        ui.view = route.name;
        if (updateHash) pushHash(routeHash(route));
        setNavActive(route.name);
        setLoading('Loading library…');
        capabilities.ready().then(() => {
          if (nonce === ui.viewNonce) openRoute(route, { updateHash: false });
        });
        return true;
      }
      const caps = capabilities.current();
      if (caps.state === 'none') return false;
      if (caps.state === 'unknown') {
        showToolsCard(route, updateHash, core.WORDS.capsTitle, core.WORDS.capsBody,
          '<button type="button" class="btn btn-primary" data-caps-retry>Try again</button>');
        return true;
      }
      // Wanted opens in either mode once the server offers it; until then it says so
      if (route.name === 'wanted' && !wantedOffered(caps)) {
        showToolsCard(route, updateHash, 'This part of the library is on its way', 'It opens here in a coming update.');
        return true;
      }
      // Navidrome mode keeps the classic pages; Songs, Needs attention and Trash say why they
      // can't open
      if (!caps.octoMode && route.name !== 'wanted') {
        if (!MANAGE_ONLY.has(route.name)) return false;
        const canAdmin = ui.userProfile?.adminRole !== false;
        const body = canAdmin
          ? `${core.WORDS.navidromeLine} Switch to Octo's built-in server to edit tags and artwork, run Needs attention, and build live smart playlists.`
          : core.WORDS.navidromeLine;
        const action = canAdmin
          ? `<a class="btn btn-primary" href="${esc(adminHref('/admin#migration'))}">Move to Octo</a>`
          : '';
        showToolsCard(route, updateHash, 'Library tools', body, action);
        return true;
      }
      if ((route.name === 'attention' || route.name === 'trash') && !caps.canManage) {
        const name = client.getSession()?.username || '';
        showToolsCard(route, updateHash, 'Library tools', core.listenerLine(name),
          '<button type="button" class="btn" data-caps-switch>Switch account</button>');
        return true;
      }
      ++ui.viewNonce;
      if (typeof beginViewLoad === 'function') beginViewLoad();
      ui.view = route.name;
      if (updateHash) pushHash(routeHash(route));
      setNavActive(route.name);
      if (!manage.renderRoute(route)) return false;
      if (typeof animateStage === 'function') animateStage();
      return true;
    }

    function showManaged(route, { updateHash = true } = {}) {
      if (!manageTakesRoute(route, { updateHash })) {
        if (route?.name === 'songs') {
          showSongs({ updateHash, route });
          return;
        }
        showAlbums(ui.albumSort, { updateHash });
      }
    }

    function liveRadioNow(snap) {
      return {
        url: snap.activeRadio?.streamUrl || '',
        playing: Boolean(snap.playing),
        loading: Boolean(snap.loading),
        failed: Boolean(snap.radioFailed),
      };
    }

    function radioCardHtml(key, station, live) {
      const radio = root.OctoRadioStationsPage;
      const state = radio.stateOf(live, station);
      const chip = radio.LOOKS[state].chip;
      const attrs = `data-play-radio-id="${esc(key)}"`;
      return `
        <div class="radio-card${state === 'idle' ? '' : ' is-live'}" data-radio-card="${esc(key)}" data-radio-state="${state}">
          <div class="radio-info">
            <div class="radio-name">${esc(station.name)}</div>
            <div class="radio-sub${state === 'failed' ? ' is-error' : ''}">${esc(chip || radio.sourceWords(station))}</div>
          </div>
          ${radio.listenHtml(esc, station, state, attrs, state === 'idle' ? ' btn-primary' : '')}
        </div>`;
    }

    function followRadio(snap) {
      const live = liveRadioNow(snap);
      const sig = JSON.stringify(live);
      if (sig === ui.lastRadioSig) return;
      ui.lastRadioSig = sig;
      if (ui.view === 'explore') {
        $('main-stage').querySelectorAll('[data-radio-card]').forEach(card => {
          const key = card.dataset.radioCard;
          const station = ui.radioStations.get(key);
          if (!station || card.dataset.radioState === root.OctoRadioStationsPage.stateOf(live, station)) return;
          const focused = card.contains(doc.activeElement);
          const box = doc.createElement('div');
          box.innerHTML = radioCardHtml(key, station, live);
          const fresh = box.firstElementChild;
          card.replaceWith(fresh);
          if (focused) fresh.querySelector('button').focus();
        });
      }
      window.dispatchEvent(new CustomEvent('octo-radio-change'));
    }

    function playerPagesHost() {
      if (!ui.playerPages && root.OctoPlayerPages) {
        ui.playerPages = root.OctoPlayerPages.host({
          client, esc, announce, openModal, closeModal, stateCard, setLoading, animateStage, pushHash, setNavActive,
          stage: () => $('main-stage'),
          beginView: name => {
            const nonce = ++ui.viewNonce;
            const signal = beginViewLoad();
            ui.view = name;
            return { signal, live: () => nonce === ui.viewNonce };
          },
          profile: () => Promise.resolve(ui.profilePromise).then(() => ui.userProfile || null),
          toast: (message, kind, opts) => toast(message, kind, { showArt: false, ...opts }),
          adminHref,
          playRadio: station => engine.playRadio(station),
          toggleRadio: () => engine.togglePlay(),
          liveRadio: () => liveRadioNow(engine.getSnapshot()),
          fetch: (url, init) => fetch(url, init),
          deviceHeaders: () => connectKit.deviceHeaders(connectIdentity),
        });
      }
      return ui.playerPages || null;
    }

    // The smart playlist builder opens over the Playlists page
    function showSmart(route, { updateHash = true } = {}) {
      if (updateHash) pushHash(`#/smart/${encodeURIComponent(route.id)}`);
      if (ui.view !== 'playlists') showPlaylists({ updateHash: false });
      const core = root.OctoManageCore;
      if (!manage || !capabilities || !core) {
        toast("Library tools didn't load. Reload the page to try again.", 'error');
        return;
      }
      const mine = manage;
      capabilities.ready().then(caps => {
        if (manage !== mine || window.location.hash.indexOf('#/smart/') !== 0) return;
        if (!caps.octoMode) {
          toast(caps.state === 'unknown' ? core.WORDS.unreachable : core.WORDS.navidromeLine, 'error');
          window.history.replaceState(window.history.state, '', '#/playlists');
          return;
        }
        manage.renderRoute(route);
      });
    }

    // Plays whole albums or artists picked in the library tools, in the order shown
    async function resolveSongsForKind(kind, items) {
      const list = Array.isArray(items) ? items.filter(Boolean) : [];
      if (!list.length) return [];
      if (kind === 'song') return list.slice(0, 1000);
      const songs = [];
      for (const item of list) {
        if (kind === 'album') {
          songs.push(...((await client.getAlbum(item.id))?.song || []));
        } else if (kind === 'artist') {
          const artist = await client.getArtist(item.id);
          for (const album of artist?.album || []) {
            songs.push(...((await client.getAlbum(album.id))?.song || []));
            if (songs.length >= 1000) break;
          }
        }
        if (songs.length >= 1000) break;
      }
      return songs.slice(0, 1000);
    }

    async function playNextItems(kind, items) {
      try {
        const songs = await resolveSongsForKind(kind, items);
        if (!songs.length) return;
        for (let i = songs.length - 1; i >= 0; i -= 1) engine.playNext(songs[i]);
        if (songs.length === 1) {
          toast(`Playing "${songs[0].title || 'song'}" next${onDevice()}`, 'info', queueNote({ track: songs[0] }));
        } else {
          toast(`Playing ${songs.length} songs next${onDevice()}`, 'info', queueNote({ showArt: false }));
        }
      } catch (err) {
        toast(err.message, 'error');
      }
    }

    async function enqueueItems(kind, items) {
      try {
        const songs = await resolveSongsForKind(kind, items);
        if (!songs.length) return;
        engine.enqueue(songs);
        if (songs.length === 1) {
          toast(`Added "${songs[0].title || 'song'}" to queue${onDevice()}`, 'info', queueNote({ track: songs[0] }));
        } else {
          toast(`Added ${songs.length} songs to queue${onDevice()}`, 'info', queueNote({ showArt: false }));
        }
      } catch (err) {
        toast(err.message, 'error');
      }
    }

    async function addItemsToPlaylist(kind, items) {
      try {
        const songs = await resolveSongsForKind(kind, items);
        const ids = songs.map(s => s?.id).filter(Boolean);
        if (!ids.length) return;
        openAddToPlaylistModal(ids.length === 1 ? ids[0] : ids);
      } catch (err) {
        toast(err.message, 'error');
      }
    }

    async function playManagedItems(kind, items) {
      try {
        const songs = await resolveSongsForKind(kind, items);
        if (songs.length) playTracksWithUndo(songs.slice(0, 1000), 0);
      } catch (err) {
        toast(err.message, 'error');
      }
    }

    function startLibraryTools() {
      const Manage = root.OctoManage;
      const core = root.OctoManageCore;
      if (manage) manage.destroy();
      manage = null;
      if (!Manage?.createManage || !core?.createCapabilityGate) return;
      if (!capabilities) {
        capabilities = core.createCapabilityGate(async () => {
          const [extensions, profile] = await Promise.all([
            client.getOpenSubsonicExtensions({ timeoutMs: core.CAPS_TIMEOUT_MS }),
            ui.profilePromise,
          ]);
          return { extensions, profile };
        });
      }
      manage = Manage.createManage({
        doc,
        win: window,
        client,
        hosts: {
          bar: $('manage-bar-host'),
          inspector: $('manage-inspector-host'),
          sheet: $('manage-sheet-host'),
          pop: $('manage-pop-host'),
          slab: $('player-slab'),
          toast: $('toast-host'),
        },
        esc,
        fmtTime,
        toast,
        announce,
        openModal,
        closeModal,
        libraryTabs,
        stageEl: () => $('main-stage'),
        returnScroll: () => ui.pages?.target(),
        playTracks: (tracks, startIndex) => playTracksWithUndo(tracks, startIndex),
        togglePlayPause: () => engine.togglePlay(),
        playItems: playManagedItems,
        playNextItems,
        enqueueItems,
        openItemMenu: opts => openItemContextMenu(opts),
        keeper: ui.keeper,
        nowPlaying: () => {
          const snap = engine.getSnapshot();
          return { id: snap.track?.id, playing: snap.playing };
        },
        openAlbum: id => navigateRoute({ name: 'album', id }),
        openArtist: id => navigateRoute({ name: 'artist', id }),
        openRoute: route => openRoute(route, { updateHash: false }),
        navigate: hash => navigateRoute(parseRouteHash(hash), { hash }),
        showPlaylists: opts => showPlaylists(opts),
        coverArtUrl: (id, size) => client.coverArtUrl(id, size),
        playlists: () => ui.playlists,
        refreshPlaylists: () => refreshSidebarPlaylists(),
        username: () => client.getSession()?.username || '',
        onOverlayChange: () => {
          syncOverlayScrollLock();
          syncSheetBackLayers();
        },
        restoreAddress: hash => restoreAddress(hash),
        leaveSmartAddress: () => leaveSmartAddress(),
        onRunCompleted: ({ hasList }) => {
          if (typeof clearViewCache === 'function') clearViewCache();
          const refreshableViews = new Set(['album', 'artist', 'playlist', 'favorites', 'home', 'search', 'recent', 'genre']);
          if (!hasList && refreshableViews.has(ui.view)) {
            openRoute(parseRouteHash(window.location?.hash || ''), { updateHash: false, preserveManage: true });
          }
        },
      });
      loadCapabilities();
    }

    let lastCapsRefreshAt = 0;
    let capsRefreshInFlight = null;
    let serverModeChannel = null;

    async function refreshCapabilitiesAndUpgrade({ force = false } = {}) {
      if (!manage || !capabilities) return null;
      if (typeof client?.isSignedIn === 'function' && !client.isSignedIn()) return null;
      if (capabilities.status?.() === 'loading' || capsRefreshInFlight) return capsRefreshInFlight;
      const now = Date.now();
      if (!force && lastCapsRefreshAt && (now - lastCapsRefreshAt) < 10000) return null;
      lastCapsRefreshAt = now;
      const prev = capabilities.current ? capabilities.current() : null;
      const prevSnap = {
        octoMode: Boolean(prev?.octoMode),
        canManage: Boolean(prev?.canManage),
        hasWanted: Boolean(prev?.hasWanted),
      };
      const mine = manage;
      if (typeof hydrateUserProfile === 'function') ui.profilePromise = hydrateUserProfile();
      const task = (async () => {
        try {
          const next = await capabilities.start();
          if (!next || manage !== mine || next.state !== 'ok') return next || null;
          const changed = Boolean(next.octoMode) !== prevSnap.octoMode
            || Boolean(next.canManage) !== prevSnap.canManage
            || Boolean(next.hasWanted) !== prevSnap.hasWanted;
          if (!changed) return next;
          manage.setCapabilities(next);
          if (typeof clearViewCache === 'function') clearViewCache();
          if (typeof syncManageChrome === 'function') syncManageChrome();
          if (typeof refreshSidebarPlaylists === 'function') refreshSidebarPlaylists();
          if (next.octoMode && !prevSnap.octoMode) {
            toast('Octo built-in library tools are now active.', 'info', { showArt: false });
          }
          const currentRoute = parseRouteHash(window.location?.hash || '');
          openRoute(currentRoute, { updateHash: false });
          return next;
        } finally {
          if (capsRefreshInFlight === task) capsRefreshInFlight = null;
        }
      })();
      capsRefreshInFlight = task;
      return task;
    }

    function bindServerModeRefreshListeners() {
      try {
        if (typeof BroadcastChannel === 'function') {
          serverModeChannel = new BroadcastChannel('octo-server-mode');
          serverModeChannel.onmessage = () => {
            refreshCapabilitiesAndUpgrade({ force: true });
          };
        }
      } catch {
        serverModeChannel = null;
      }
      if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
        window.addEventListener('storage', ev => {
          if (ev?.key === 'octo.server.modeChangedAt') {
            refreshCapabilitiesAndUpgrade({ force: true });
          }
        });
        window.addEventListener('focus', () => {
          if (!capabilities?.current?.()?.octoMode) {
            refreshCapabilitiesAndUpgrade();
          }
        });
        window.addEventListener('pagehide', () => {
          if (serverModeChannel) {
            try { serverModeChannel.close(); } catch {}
            serverModeChannel = null;
          }
        });
      }
    }
    bindServerModeRefreshListeners();

    // refreshProfile reads the signed-in profile again first. Try again and a page back from
    // the browser's cache ask for it: a profile that timed out once must not keep the answer
    // at "Couldn't reach Octo" until a reload.
    function loadCapabilities(refreshProfile = false) {
      if (!manage || !capabilities) return;
      if (refreshProfile) ui.profilePromise = hydrateUserProfile();
      const mine = manage;
      capabilities.start().then(caps => {
        if (!caps || manage !== mine) return;
        manage.setCapabilities(caps);
        if (typeof syncManageChrome === 'function') syncManageChrome();
        else refreshLibraryTabs();
        if (ui.view === 'playlists' && caps.octoMode) showPlaylists({ updateHash: false });
        if (caps.canManage && ui.view === 'album' && ui.detailAlbum?.id && typeof showAlbumDetail === 'function') {
          showAlbumDetail(ui.detailAlbum.id, { updateHash: false });
        } else if (caps.canManage && ui.view === 'artist' && ui.detailArtist?.id && typeof showArtistDetail === 'function') {
          showArtistDetail(ui.detailArtist.id, { updateHash: false });
        }
      });
    }

    // Empty and error states always carry a mark, a plain heading and the next step
    function stateCard(title, body = '', { icon = 'pi-note', action = '', tone = '' } = {}) {
      return `
        <div class="state-card${tone ? ` is-${tone}` : ''}">
          <div class="state-mark" aria-hidden="true"><svg class="ic"><use href="#${icon}"/></svg></div>
          <h3>${esc(title)}</h3>
          ${body ? `<p>${esc(body)}</p>` : ''}
          ${action}
        </div>`;
    }

    function keepsStage() {
      return Boolean(ui.stageKept && root.OctoStageKeeper?.holdsRows($('main-stage')));
    }

    // Loading shows the shape of what is coming: a grid of ghost covers, or a quiet spinner
    function setLoading(label = 'Loading…', kind = 'grid') {
      if (keepsStage()) return;
      ui.stageKept = true;
      ui.stageEntered = false;
      ui.pages?.hold();
      const sr = `<span class="sr-only" role="status">${esc(label)}</span>`;
      if (kind === 'grid') {
        const card = '<div class="skeleton-card"><div class="sk-art"></div><div class="sk-line"></div><div class="sk-line short"></div></div>';
        $('main-stage').innerHTML = `${sr}<div class="sk-title" aria-hidden="true"></div><div class="skeleton-grid" aria-hidden="true">${card.repeat(10)}</div>`;
        return;
      }
      $('main-stage').innerHTML = `<div class="state-card is-loading">${sr}<div class="state-mark" aria-hidden="true"></div></div>`;
    }

    function setError(problem, onRetry = null) {
      const message = typeof problem === 'string' ? problem : problem?.message || 'Something went wrong.';
      if (onRetry && Number(problem?.code) !== 70 && keepsStage()) {
        toast(`This page could not be refreshed. ${message}`, 'error', { showArt: false, actionLabel: 'Try again', onAction: onRetry });
        return;
      }
      $('main-stage').innerHTML = stateCard('Could not load this page', message, {
        icon: 'pi-signal',
        tone: 'error',
        action: onRetry ? '<button type="button" class="btn btn-primary" id="btn-retry-stage">Try again</button>' : '',
      });
      if (onRetry) {
        $('btn-retry-stage')?.addEventListener('click', onRetry);
      }
    }

    // Titles stay whole on one line: they step down in size to fit, and only a title too
    // long even at the floor size wraps between words. Never clipped, never an ellipsis.
    function fitTitles(scope) {
      const rootEl = scope || doc;
      rootEl.querySelectorAll('.page-head h1, .detail-info h1, .imm-title').forEach(el => {
        el.style.fontSize = '';
        el.style.whiteSpace = '';
        if (!el.clientWidth) return;
        const base = parseFloat(getComputedStyle(el).fontSize) || 30;
        const floor = el.classList.contains('imm-title') ? 17 : 20;
        let size = base;
        while (el.scrollWidth > el.clientWidth + 1 && size > floor) {
          size -= 1;
          el.style.fontSize = `${size}px`;
        }
        if (el.scrollWidth > el.clientWidth + 1) el.style.whiteSpace = 'normal';
      });
    }

    function renderSidebarPlaylists(list) {
      ui.playlists = list;
      const box = $('sidebar-playlist-list');
      if (!box) return;
      if (!list.length) {
        box.innerHTML = '<div class="sidebar-empty">Playlists you make show up here.</div>';
        if (typeof syncNavThumb === 'function') syncNavThumb(true);
        return;
      }
      box.innerHTML = list.map(pl => {
        const coverUrl = pl.coverArt ? client.coverArtUrl(pl.coverArt, 64) : '';
        const coverFallback = '<span class="art-fallback" aria-hidden="true"><svg class="ic" aria-hidden="true"><use href="#pi-playlist"/></svg></span>';
        const cover = coverUrl
          ? `${coverFallback}<img src="${esc(coverUrl)}" alt="" data-art-img="1" loading="lazy" decoding="async" />`
          : coverFallback;
        const count = Number(pl.songCount || 0);
        const isActive = ui.view === 'playlist' && String(pl.id) === String(ui.activePlaylistId || '');
        return `
        <button type="button" class="sidebar-pl-btn${isActive ? ' active' : ''}" data-open-playlist="${esc(pl.id)}" title="${esc(pl.name)}"${isActive ? ' aria-current="page"' : ''}>
          <span class="sidebar-pl-cover" aria-hidden="true">${cover}</span>
          <span class="sidebar-pl-name">${esc(pl.name)}</span>
          <span class="sidebar-pl-count" aria-label="${count} ${count === 1 ? 'track' : 'tracks'}">${esc(count)}</span>
        </button>`;
      }).join('');
      if (typeof syncNavThumb === 'function') syncNavThumb(true);
    }

    async function refreshSidebarPlaylists(opts = {}) {
      const user = client.getSession?.()?.username || '';
      let list = [];
      let ok = false;
      try {
        list = await client.getPlaylists(opts);
        ok = true;
      } catch (err) {
        if (err?.aborted) throw err;
        list = [];
      }
      if ((typeof client.isSignedIn === 'function' && !client.isSignedIn()) || (client.getSession?.()?.username || '') !== user) {
        return [];
      }
      if (ok && typeof viewCache !== 'undefined' && viewCache) {
        viewCache.playlists = { items: list, ts: Date.now() };
      }
      renderSidebarPlaylists(list);
      return list;
    }

    function loadClassicSongsCatalog({ concurrency = 2, signal = null, onProgress = null, force = false } = {}) {
      const cache = typeof viewCache !== 'undefined' ? viewCache : null;
      const pageSize = typeof SONGS_PAGE_SIZE === 'number' && SONGS_PAGE_SIZE > 0 ? SONGS_PAGE_SIZE : 500;
      const maxCatalog = typeof SONGS_MAX_CATALOG === 'number' && SONGS_MAX_CATALOG > 0 ? SONGS_MAX_CATALOG : 50000;
      const desiredConcurrency = Math.max(1, Math.min(4, Number(concurrency) || 1));
      const abortErr = () => {
        const err = new Error('Request cancelled.');
        err.name = 'AbortError';
        err.aborted = true;
        return err;
      };

      if (signal?.aborted) return Promise.reject(abortErr());

      if (force && cache) {
        if (cache.songsInFlight) {
          try { cache.songsInFlight.abort(); } catch {}
          cache.songsInFlight = null;
        }
        cache.songs = null;
      }

      let job = cache?.songsInFlight || null;
      if (!job) {
        const Controller = typeof AbortController === 'function' ? AbortController : null;
        const controller = Controller ? new Controller() : null;
        const listeners = new Set();
        const foregroundSignals = new Set();
        let hasBackground = false;
        let currentConcurrency = desiredConcurrency;
        let aborted = false;
        let page0Done = false;
        let stopScheduling = false;
        let activeWorkers = 0;
        let nextPage = 1;
        let maxPageScheduled = 0;
        let shortPageIndex = Infinity;
        let failedError = null;
        let failedPageIndex = Infinity;
        let settled = false;
        const pages = new Map();
        const liveSeenIds = new Set();
        let liveCount = 0;
        let resolveJob;
        let rejectJob;

        const notifyProgress = () => {
          for (const fn of listeners) {
            try { fn(liveCount); } catch {}
          }
        };

        const finishIfReady = () => {
          if (settled || activeWorkers > 0) return;
          if (!aborted && !failedError && !stopScheduling) return;
          settled = true;
          if (cache && cache.songsInFlight === job) cache.songsInFlight = null;
          if (aborted) {
            pages.clear();
            liveSeenIds.clear();
            listeners.clear();
            foregroundSignals.clear();
            rejectJob(abortErr());
            return;
          }
          if (failedError && failedPageIndex <= shortPageIndex) {
            pages.clear();
            liveSeenIds.clear();
            listeners.clear();
            foregroundSignals.clear();
            rejectJob(failedError);
            return;
          }
          const finalSongs = [];
          const seen = new Set();
          let hitCap = false;
          for (let p = 0; p <= maxPageScheduled; p += 1) {
            if (!pages.has(p)) break;
            const batch = pages.get(p);
            for (const s of batch) {
              const sid = s?.id;
              if (sid) {
                if (seen.has(sid)) continue;
                seen.add(sid);
              }
              finalSongs.push(s);
              if (finalSongs.length >= maxCatalog) {
                hitCap = true;
                break;
              }
            }
            if (hitCap || batch.length < pageSize) break;
          }
          pages.clear();
          liveSeenIds.clear();
          listeners.clear();
          foregroundSignals.clear();
          job.songs = finalSongs;
          const result = { songs: finalSongs, complete: !hitCap, fallback: false, ts: Date.now() };
          if (cache && (typeof client.isSignedIn !== 'function' || client.isSignedIn())) {
            cache.songs = result;
          }
          resolveJob(result);
        };

        const recordBatchProgress = batch => {
          let added = 0;
          for (const s of batch) {
            const sid = s?.id;
            if (sid) {
              if (liveSeenIds.has(sid)) continue;
              liveSeenIds.add(sid);
            }
            added += 1;
            job.songs.push(s);
          }
          liveCount += added;
          if (added > 0) notifyProgress();
          return added;
        };

        const spawnWorkers = () => {
          if (!page0Done || stopScheduling || aborted || failedError) return;
          while (activeWorkers < currentConcurrency && !stopScheduling && !aborted && !failedError) {
            if (nextPage * pageSize >= maxCatalog) {
              stopScheduling = true;
              break;
            }
            const p = nextPage;
            nextPage += 1;
            activeWorkers += 1;
            fetchPage(p);
          }
        };

        const fetchPage = pageIndex => {
          if (pageIndex > maxPageScheduled) maxPageScheduled = pageIndex;
          const offset = pageIndex * pageSize;
          const reqOpts = {
            artistCount: 0,
            albumCount: 0,
            songCount: pageSize,
            songOffset: offset,
            ...(controller ? { signal: controller.signal } : {}),
          };
          client.search3('', reqOpts).then(res => {
            activeWorkers -= 1;
            if (settled || aborted) {
              finishIfReady();
              return;
            }
            const batch = Array.isArray(res?.songs) ? res.songs : [];
            pages.set(pageIndex, batch);
            const added = recordBatchProgress(batch);
            if (batch.length < pageSize || (pageIndex > 0 && batch.length > 0 && added === 0)) {
              if (pageIndex < shortPageIndex) shortPageIndex = pageIndex;
              stopScheduling = true;
            } else if (liveCount >= maxCatalog) {
              stopScheduling = true;
            }
            if (pageIndex === 0) page0Done = true;
            if (!stopScheduling) spawnWorkers();
            finishIfReady();
          }, err => {
            activeWorkers -= 1;
            if (settled) return;
            if (aborted || err?.aborted) {
              if (!failedError) aborted = true;
              finishIfReady();
              return;
            }
            if (pageIndex > shortPageIndex) {
              finishIfReady();
              return;
            }
            if (pageIndex === 0 && !isSubsonicAuthError(err)) {
              stopScheduling = true;
              const fbOpts = controller ? { signal: controller.signal } : {};
              client.getRandomSongs(100, fbOpts).then(fallbackSongs => {
                if (settled) return;
                settled = true;
                if (cache && cache.songsInFlight === job) cache.songsInFlight = null;
                if (aborted) {
                  rejectJob(abortErr());
                  return;
                }
                const list = Array.isArray(fallbackSongs) ? fallbackSongs : [];
                job.songs = list;
                const result = { songs: list, complete: false, fallback: true, ts: Date.now() };
                resolveJob(result);
              }, fbErr => {
                if (settled) return;
                settled = true;
                if (cache && cache.songsInFlight === job) cache.songsInFlight = null;
                rejectJob(aborted || fbErr?.aborted ? abortErr() : fbErr);
              });
              return;
            }
            if (pageIndex < failedPageIndex) {
              failedPageIndex = pageIndex;
              failedError = err;
            }
            stopScheduling = true;
            if (controller) {
              try { controller.abort(); } catch {}
            }
            finishIfReady();
          });
        };

        const promise = new Promise((resolve, reject) => {
          resolveJob = resolve;
          rejectJob = reject;
        });

        job = {
          promise,
          songs: [],
          get loadedCount() { return liveCount; },
          addListener(fn) {
            if (typeof fn === 'function') listeners.add(fn);
          },
          removeListener(fn) {
            listeners.delete(fn);
          },
          upgradeConcurrency(next) {
            if (next > currentConcurrency) {
              currentConcurrency = next;
              spawnWorkers();
            }
          },
          addCaller(callerSignal) {
            if (!callerSignal) {
              hasBackground = true;
              return () => {};
            }
            foregroundSignals.add(callerSignal);
            return () => {
              foregroundSignals.delete(callerSignal);
              if (foregroundSignals.size === 0 && !hasBackground && !settled) {
                job.abort();
              } else if (foregroundSignals.size === 0 && hasBackground) {
                currentConcurrency = 1;
              }
            };
          },
          abort() {
            if (aborted || settled) return;
            aborted = true;
            stopScheduling = true;
            settled = true;
            if (cache && cache.songsInFlight === job) cache.songsInFlight = null;
            if (controller) {
              try { controller.abort(); } catch {}
            }
            rejectJob(abortErr());
          },
        };

        if (cache) cache.songsInFlight = job;
        activeWorkers = 1;
        fetchPage(0);
      } else {
        job.upgradeConcurrency(desiredConcurrency);
      }

      if (typeof onProgress === 'function') {
        job.addListener(onProgress);
        if (job.loadedCount > 0) {
          try { onProgress(job.loadedCount); } catch {}
        }
      }

      const releaseCaller = job.addCaller(signal);

      if (!signal) {
        return job.promise.finally(() => {
          if (typeof onProgress === 'function') job.removeListener(onProgress);
          releaseCaller();
        });
      }

      return new Promise((resolve, reject) => {
        const onAbort = () => {
          if (typeof onProgress === 'function') job.removeListener(onProgress);
          releaseCaller();
          reject(abortErr());
        };
        if (signal.aborted) {
          onAbort();
          return;
        }
        signal.addEventListener('abort', onAbort, { once: true });
        job.promise.then(res => {
          signal.removeEventListener('abort', onAbort);
          if (typeof onProgress === 'function') job.removeListener(onProgress);
          releaseCaller();
          resolve(res);
        }, err => {
          signal.removeEventListener('abort', onAbort);
          if (typeof onProgress === 'function') job.removeListener(onProgress);
          releaseCaller();
          reject(err);
        });
      });
    }

    async function showHome({ updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      ui.view = 'home';
      if (updateHash) pushHash('#/home');
      setNavActive('home');

      const cache = typeof viewCache !== 'undefined' ? viewCache : null;
      const ttl = typeof CACHE_TTL !== 'undefined' ? CACHE_TTL.home : 45000;
      const reqOpts = signal ? { signal } : {};
      const homeSig = data => [
        (data.newest || []).map(a => a.id).join(','),
        (data.recent || []).map(a => a.id).join(','),
        (data.frequent || []).map(a => a.id).join(','),
      ].join('|');

      const renderHome = (data, animate) => {
        const newest = data.newest || [];
        const recent = data.recent || [];
        const frequent = data.frequent || [];
        const user = client.getSession?.()?.username || '';
        const greet = `${greetingForHour(new Date().getHours())}${user ? `, ${user}` : ''}`;

        const featureTiles = recent.slice(0, 6).map(album => {
          if (typeof ui !== 'undefined' && ui?.stageAlbums instanceof Map && album?.id !== undefined && album?.id !== null) {
            ui.stageAlbums.set(String(album.id), album);
          }
          const sub = [album.artist, album.year ? String(album.year) : ''].filter(Boolean).join(' · ');
          return `
            <article class="feature-tile" data-open-album="${esc(album.id)}" tabindex="0" role="button" aria-label="${esc(album.name || album.title || 'Album')}">
              <div class="feature-art">${artImgTag(album.coverArt || album.id, 160)}</div>
              <div class="feature-text">
                <div class="feature-title">${esc(album.name || album.title || 'Untitled Album')}</div>
                <div class="feature-sub">${esc(sub || 'Unknown artist')}</div>
              </div>
              <button type="button" class="feature-play" data-play-album="${esc(album.id)}" aria-label="Play ${esc(album.name || album.title || 'album')}">
                <svg class="ic"><use href="#pi-play"/></svg>
              </button>
            </article>`;
        }).join('');

        const renderShelf = (title, albums, sortKey) => {
          if (!albums.length) return '';
          return `
            <section class="shelf">
              <div class="shelf-head">
                <h2>${esc(title)}</h2>
                <button type="button" class="shelf-link" data-open-albums-sort="${esc(sortKey)}">See all<svg class="ic"><use href="#pi-chev-right"/></svg></button>
              </div>
              <div class="carousel-wrap">
                <button type="button" class="carousel-arrow prev" data-carousel-dir="-1" aria-label="Scroll left">
                  <svg class="ic"><use href="#pi-chev-left"/></svg>
                </button>
                <div class="carousel-track">${albums.slice(0, 12).map(albumCardHtml).join('')}</div>
                <button type="button" class="carousel-arrow next" data-carousel-dir="1" aria-label="Scroll right">
                  <svg class="ic"><use href="#pi-chev-right"/></svg>
                </button>
              </div>
            </section>`;
        };

        const jumpBackIn = featureTiles ? `
          <section class="shelf">
            <div class="shelf-head">
              <h2>Jump back in</h2>
              <button type="button" class="shelf-link" data-open-albums-sort="recent">See all<svg class="ic"><use href="#pi-chev-right"/></svg></button>
            </div>
            <div class="feature-grid">${featureTiles}</div>
          </section>` : '';
        const upgradeSlot = '<div id="octo-upgrade-slot" data-upgrade-variant="home" hidden></div>';
        const recentShelf = renderShelf('Recently added', newest, 'newest');
        const frequentShelf = renderShelf('Most played', frequent, 'frequent');
        const hasShelves = Boolean(jumpBackIn || recentShelf || frequentShelf);
        const homeShuffleBtn = hasShelves
          ? `<button type="button" class="btn btn-sm home-shuffle-btn hide-mobile" id="btn-home-shuffle" data-action="quick-shuffle" aria-label="Shuffle library"><svg class="ic" aria-hidden="true"><use href="#pi-shuffle"/></svg><span>Shuffle library</span></button>`
          : '';
        let html = `
          <header class="page-head home-page-head">
            <div class="home-head-row">
              <h1>${esc(greet)}</h1>
              ${homeShuffleBtn}
            </div>
          </header>`;

        if (!hasShelves) {
          if (data.scanStatus?.scanning && typeof renderScanningLibraryCard === 'function') {
            html += upgradeSlot + renderScanningLibraryCard(data.scanStatus);
          } else {
            html += upgradeSlot + stateCard(
              'No music here yet',
              'Point Octo at your music folder in the admin dashboard and run a scan. Your albums show up here as soon as it finishes.',
              { icon: 'pi-disc', action: `<a class="btn btn-primary" href="${esc(adminHref())}">Open admin</a>` },
            );
          }
        } else {
          html += [jumpBackIn, upgradeSlot, recentShelf, frequentShelf].filter(Boolean).join('');
        }
        $('main-stage').innerHTML = html;
        if (!hasShelves && data.scanStatus?.scanning) {
          const showNowBtn = $('btn-scan-show-now');
          if (showNowBtn) {
            showNowBtn.addEventListener('click', () => {
              if (nonce !== ui.viewNonce) return;
              if (typeof stopInitialLibraryScanWatch === 'function') stopInitialLibraryScanWatch();
              if (cache) cache.home = null;
              showHome({ updateHash: false });
            });
          }
          if (typeof watchInitialLibraryScan === 'function') {
            watchInitialLibraryScan(nonce, () => {
              if (cache) cache.home = null;
              showHome({ updateHash: false });
            });
          }
        }
        if (typeof syncUpgradePromo === 'function') syncUpgradePromo();
        if (animate && typeof animateStage === 'function') animateStage();
      };

      const schedulePrewarm = () => {
        if (!cache || typeof loadClassicSongsCatalog !== 'function') return;
        if (cache.songs || cache.songsInFlight) return;
        if (cache.homePrewarmTimer !== null) clearTimeout(cache.homePrewarmTimer);
        cache.homePrewarmTimer = setTimeout(() => {
          cache.homePrewarmTimer = null;
          if (typeof client.isSignedIn === 'function' && !client.isSignedIn()) return;
          const caps = typeof capabilities !== 'undefined' && capabilities?.current ? capabilities.current() : null;
          if (!caps || caps.state !== 'ok' || caps.octoMode) return;
          if (cache.songs || cache.songsInFlight) return;
          loadClassicSongsCatalog({ concurrency: 1 }).catch(() => {});
        }, 1200);
      };

      const fetchHome = async () => {
        const [newest, recent, frequent] = await Promise.all([
          client.getAlbumList2('newest', 12, 0, reqOpts),
          client.getAlbumList2('recent', 12, 0, reqOpts),
          client.getAlbumList2('frequent', 12, 0, reqOpts),
        ]);
        let scanStatus = null;
        if (
          newest.length === 0
          && recent.length === 0
          && frequent.length === 0
          && typeof client.getScanStatus === 'function'
        ) {
          scanStatus = await client.getScanStatus(reqOpts).catch(() => null);
        }
        return { newest, recent, frequent, scanStatus, ts: Date.now() };
      };

      const cached = cache?.home && !cache.home.scanStatus?.scanning ? cache.home : null;
      if (cached) {
        renderHome(cached, true);
        schedulePrewarm();
        if (Date.now() - cached.ts > ttl) {
          const prevSig = homeSig(cached);
          fetchHome().then(fresh => {
            if (cache && (typeof client.isSignedIn !== 'function' || client.isSignedIn())) {
              const hasAny = fresh.newest.length > 0 || fresh.recent.length > 0 || fresh.frequent.length > 0;
              cache.home = hasAny ? fresh : null;
            }
            if (nonce !== ui.viewNonce) return;
            if (homeSig(fresh) !== prevSig || fresh.scanStatus?.scanning) renderHome(fresh, false);
          }).catch(() => {});
        }
        return;
      }

      setLoading('Loading your library…');
      try {
        const fresh = await fetchHome();
        if (cache && (typeof client.isSignedIn !== 'function' || client.isSignedIn())) {
          const hasAny = fresh.newest.length > 0 || fresh.recent.length > 0 || fresh.frequent.length > 0;
          cache.home = hasAny ? fresh : null;
        }
        if (nonce !== ui.viewNonce) return;
        renderHome(fresh, true);
        if (!fresh.scanStatus?.scanning) schedulePrewarm();
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showHome({ updateHash: false }));
      }
    }

    async function showSongs({ updateHash = true, route = null, forceRefresh = false } = {}) {
      if (manageTakesRoute(route || { name: 'songs' }, { updateHash })) return;
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      ui.view = 'songs';
      if (updateHash) pushHash('#/songs');
      setNavActive('songs');

      const cache = typeof viewCache !== 'undefined' ? viewCache : null;
      const ttl = typeof CACHE_TTL !== 'undefined' ? CACHE_TTL.songs : 180000;
      const renderStep = typeof SONGS_RENDER_STEP === 'number' && SONGS_RENDER_STEP > 0 ? SONGS_RENDER_STEP : 150;

      if (forceRefresh) ui.stageKept = false;
      if (forceRefresh && cache) {
        if (cache.songsInFlight) {
          try { cache.songsInFlight.abort(); } catch {}
          cache.songsInFlight = null;
        }
        cache.songs = null;
      }

      const safeEsc = typeof esc === 'function' ? esc : v => String(v ?? '');
      const sortFn = typeof sortClassicSongs === 'function' ? sortClassicSongs : list => list.slice();
      const fmtDur = typeof fmtCompactDuration === 'function'
        ? fmtCompactDuration
        : sec => {
            const total = Math.max(0, Math.floor(Number(sec) || 0));
            if (total <= 0) return '';
            const h = Math.floor(total / 3600);
            const m = Math.floor((total % 3600) / 60);
            return h > 0 ? `${h}h ${String(m).padStart(2, '0')}m` : `${Math.max(1, m)}m`;
          };

      if (!ui.songsSort) ui.songsSort = 'created';
      if (ui.songsDir !== 'asc' && ui.songsDir !== 'desc') {
        ui.songsDir = ui.songsSort === 'default' ? 'asc' : 'desc';
      }

      let songs = [];
      let complete = true;
      let usedFallback = false;
      let initialScanStatus = null;
      let filterText = '';
      let filterRules = {};
      let currentVisible = [];
      let renderedCount = 0;
      let renderLimit = renderStep;

      const descDefaultKeys = new Set(['created', 'playCount', 'rating', 'year']);

      const songsSig = list => (list || []).map(s => `${s.id || ''}:${s.created || ''}:${s.starred ? 1 : 0}:${s.userRating || 0}`).join(',');

      const filterFn = typeof applySongFilterRules === 'function'
        ? applySongFilterRules
        : (list, query) => {
            const term = String(query?.text || '').trim().toLowerCase();
            const r = query?.rules || {};
            if (!term && !r.favorites && !r.genre) return list;
            return list.filter(s => {
              if (r.favorites && !s.starred) return false;
              if (r.genre && String(s.genre || '').trim() !== r.genre) return false;
              if (term) {
                const hay = `${s.title || ''} ${s.artist || ''} ${s.album || ''} ${s.genre || ''} ${s.year || ''}`.toLowerCase();
                if (!hay.includes(term)) return false;
              }
              return true;
            });
          };

      const describeFn = typeof describeSongFilterRules === 'function'
        ? describeSongFilterRules
        : () => [];

      const facetsFn = typeof extractSongFilterFacets === 'function'
        ? extractSongFilterFacets
        : list => {
            const set = new Set();
            for (const s of list || []) {
              const g = String(s?.genre || '').trim();
              if (g) set.add(g);
            }
            return {
              genres: Array.from(set).sort((a, b) => a.localeCompare(b, undefined, { sensitivity: 'base', numeric: true })),
              decades: [],
            };
          };

      const disconnectObserver = () => {
        if (ui.songsObserver) {
          try { ui.songsObserver.disconnect(); } catch {}
          ui.songsObserver = null;
        }
      };

      const closeFilterMenu = () => {
        if (typeof ui.closeSongsFilterMenu === 'function') {
          const fn = ui.closeSongsFilterMenu;
          ui.closeSongsFilterMenu = null;
          fn();
        }
      };

      const clearAllFilters = () => {
        filterText = '';
        filterRules = {};
        renderLimit = renderStep;
        const inputEl = $('songs-filter-input');
        if (inputEl) inputEl.value = '';
        closeFilterMenu();
        renderList();
      };

      const renderColHead = () => {
        const headEl = $('songs-col-head');
        if (!headEl) return;
        headEl.hidden = !songs.length;
        if (!songs.length) return;
        const activeSort = ui.songsSort || 'created';
        const activeDir = ui.songsDir === 'desc' ? 'desc' : 'asc';
        const chev = `<svg class="ic sort-ic" aria-hidden="true"><use href="#${activeDir === 'desc' ? 'pi-chev-down' : 'pi-chev-up'}"/></svg>`;
        const colBtn = (key, label, cls, titleAttr = '') => {
          const on = activeSort === key && key !== 'default';
          const ariaSort = on ? (activeDir === 'desc' ? 'descending' : 'ascending') : 'none';
          const titlePart = titleAttr ? ` title="${safeEsc(titleAttr)}"` : '';
          return `<button type="button" class="songs-col-btn ${cls}${on ? ' is-active' : ''}" data-songs-col="${key}" aria-sort="${ariaSort}"${titlePart}><span>${label}</span>${on ? chev : ''}</button>`;
        };
        headEl.innerHTML = `${colBtn('default', '#', 'songs-col-num', 'Reset to Recently added')}<span class="songs-col-thumb-spacer" aria-hidden="true"></span>${colBtn('title', 'Title', 'songs-col-title')}${colBtn('album', 'Album', 'songs-col-album')}${colBtn('playCount', 'Plays', 'songs-col-plays')}<span class="songs-col-tools-spacer" aria-hidden="true"></span>${colBtn('duration', 'Time', 'songs-col-dur')}`;
      };

      const appendMoreRows = () => {
        if (nonce !== ui.viewNonce || renderedCount >= currentVisible.length) return;
        const tableEl = $('songs-table');
        if (!tableEl) return;
        const nextEnd = Math.min(currentVisible.length, renderedCount + renderStep);
        renderLimit = nextEnd;
        const chunkHtml = currentVisible
          .slice(renderedCount, nextEnd)
          .map((s, offset) => trackRowHtml(s, renderedCount + offset, { showThumb: true, showNumber: true, useListIndex: true, showColumns: true }))
          .join('');
        if (typeof tableEl.insertAdjacentHTML === 'function') {
          tableEl.insertAdjacentHTML('beforeend', chunkHtml);
        } else {
          tableEl.innerHTML += chunkHtml;
        }
        renderedCount = nextEnd;
        renderMoreFooter();
      };

      const renderMoreFooter = () => {
        disconnectObserver();
        const moreEl = $('songs-load-more');
        if (!moreEl) return;
        if (renderedCount < currentVisible.length) {
          moreEl.innerHTML = `<button type="button" class="btn btn-ghost" id="btn-load-more-songs">Show more songs (${renderedCount.toLocaleString('en-US')} of ${currentVisible.length.toLocaleString('en-US')})</button>`;
          if (typeof IntersectionObserver === 'function') {
            try {
              const obs = new IntersectionObserver(entries => {
                if (nonce !== ui.viewNonce) {
                  obs.disconnect();
                  if (ui.songsObserver === obs) ui.songsObserver = null;
                  return;
                }
                if (entries.some(e => e.isIntersecting)) appendMoreRows();
              }, { rootMargin: '320px 0px' });
              obs.observe(moreEl);
              ui.songsObserver = obs;
            } catch {}
          }
        } else {
          moreEl.innerHTML = '';
        }
      };

      const renderList = () => {
        const activeSort = ui.songsSort || 'created';
        const activeDir = ui.songsDir === 'desc' ? 'desc' : 'asc';
        const activePills = describeFn(filterRules);
        const hasRule = Object.keys(filterRules).some(k => Boolean(filterRules[k]));
        const isFiltered = Boolean(filterText.trim() || hasRule);
        const filtered = isFiltered
          ? filterFn(songs, { text: filterText, rules: filterRules })
          : songs;
        const visible = sortFn(filtered, activeSort, activeDir);
        currentVisible = visible;
        ui.detailSongs = visible;
        const hasCapMore = !complete && !usedFallback;
        const stage = $('main-stage');
        const emptyVisible = visible.length === 0;
        const playBtn = stage?.querySelector?.('[data-play-detail]');
        if (playBtn) playBtn.disabled = emptyVisible;
        const shuffleBtn = stage?.querySelector?.('[data-shuffle-detail]');
        if (shuffleBtn) shuffleBtn.disabled = emptyVisible;
        const sortSel = $('songs-sort-select');
        if (sortSel) sortSel.value = activeSort;
        const dirBtn = $('songs-sort-dir');
        if (dirBtn) {
          dirBtn.hidden = activeSort === 'default';
          const label = activeSort === 'created'
            ? (activeDir === 'desc' ? 'Newest first (click to reverse)' : 'Oldest first (click to reverse)')
            : (activeDir === 'desc' ? 'Sort ascending' : 'Sort descending');
          dirBtn.setAttribute?.('aria-label', label);
          dirBtn.title = label;
          dirBtn.innerHTML = `<svg class="ic" aria-hidden="true"><use href="#${activeDir === 'desc' ? 'pi-chev-down' : 'pi-chev-up'}"/></svg>`;
        }
        const filterClearBtn = $('songs-filter-clear');
        if (filterClearBtn) filterClearBtn.hidden = !filterText;
        const pillsHost = $('songs-filter-pills');
        if (pillsHost) {
          pillsHost.innerHTML = activePills.map(p => (
            `<button type="button" class="filter-pill" data-remove-filter="${safeEsc(p.key)}" aria-label="Remove filter ${safeEsc(p.label)}"><span>${safeEsc(p.label)}</span><svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg></button>`
          )).join('');
        }
        const clearBtn = $('songs-clear-filters');
        if (clearBtn) clearBtn.hidden = !isFiltered;
        renderColHead();
        const countEl = $('songs-count');
        if (countEl) {
          const totalSec = visible.reduce((acc, s) => acc + (Number(s.duration) || 0), 0);
          const durStr = fmtDur(totalSec);
          const durSuffix = durStr ? ` · ${durStr}` : '';
          if (!songs.length) {
            countEl.textContent = '';
          } else if (usedFallback) {
            const noun = songs.length === 1 ? 'random song' : 'random songs';
            countEl.textContent = isFiltered
              ? `${visible.length.toLocaleString('en-US')} of ${songs.length.toLocaleString('en-US')} ${noun} (fallback)${durSuffix}`
              : `${songs.length.toLocaleString('en-US')} ${noun} (fallback)${durSuffix}`;
          } else if (isFiltered) {
            countEl.textContent = `${visible.length.toLocaleString('en-US')} of ${songs.length.toLocaleString('en-US')}${hasCapMore ? '+' : ''} songs${durSuffix}`;
          } else {
            countEl.textContent = `${songs.length.toLocaleString('en-US')}${hasCapMore ? '+' : ''} ${songs.length === 1 ? 'song' : 'songs'}${durSuffix}`;
          }
        }
        const tableEl = $('songs-table');
        if (tableEl) {
          if (!songs.length) {
            renderedCount = 0;
            if (initialScanStatus?.scanning && typeof renderScanningLibraryCard === 'function') {
              tableEl.innerHTML = renderScanningLibraryCard(initialScanStatus);
            } else {
              tableEl.innerHTML = stateCard('No songs yet', 'Songs appear once your music server has scanned your library.', { icon: 'pi-disc' });
            }
          } else if (!visible.length) {
            renderedCount = 0;
            tableEl.innerHTML = stateCard('No songs match these filters', 'Take a filter off, or clear them all.', {
              icon: 'pi-filter',
              action: '<button type="button" class="btn btn-ghost" data-clear-song-filters>Clear filters</button>',
            });
          } else {
            const slice = visible.slice(0, renderLimit);
            renderedCount = slice.length;
            tableEl.innerHTML = slice.map((s, i) => trackRowHtml(s, i, { showThumb: true, showNumber: true, useListIndex: true, showColumns: true })).join('');
          }
        }
        renderMoreFooter();
      };

      const openFilterMenu = anchorBtn => {
        if (!anchorBtn || typeof doc === 'undefined' || !doc?.body) return;
        const existing = $('songs-filter-menu');
        if (existing) {
          closeFilterMenu();
          return;
        }
        let menuPage = 'main';
        const menu = doc.createElement('div');
        menu.id = 'songs-filter-menu';
        menu.className = 'filter-menu';
        menu.setAttribute('role', 'menu');
        menu.setAttribute('aria-label', 'Add song filter');

        const toggleRule = (key, value) => {
          if (filterRules[key] === value) delete filterRules[key];
          else filterRules[key] = value;
          renderLimit = renderStep;
          closeFilterMenu();
          renderList();
        };

        const checkMark = active => (active ? '<svg class="ic filter-menu-check" aria-hidden="true"><use href="#pi-check"/></svg>' : '');
        const moreMark = '<svg class="ic filter-menu-more" aria-hidden="true"><use href="#pi-chev-right"/></svg>';

        const positionMenu = () => {
          const rect = anchorBtn.getBoundingClientRect();
          const winW = window?.innerWidth || 1200;
          const winH = window?.innerHeight || 800;
          const pad = 12;
          const gap = 6;
          const rawBelow = Math.floor(winH - rect.bottom - pad - gap);
          const rawAbove = Math.floor(rect.top - pad - gap);
          const naturalH = Math.min(420, menu.scrollHeight || menu.offsetHeight || 320);
          const openAbove = rawBelow < naturalH && rawAbove > rawBelow;
          const availH = Math.max(120, Math.min(420, openAbove ? rawAbove : rawBelow));
          menu.style.maxHeight = `${availH}px`;
          const menuW = Math.max(224, menu.offsetWidth || 236);
          const menuH = Math.min(availH, menu.scrollHeight || menu.offsetHeight || availH);
          const maxLeft = Math.max(10, winW - menuW - pad);
          const left = Math.max(10, Math.min(Math.round(rect.left), maxLeft));
          const top = openAbove
            ? Math.max(pad, Math.round(rect.top - menuH - gap))
            : Math.max(pad, Math.min(Math.round(rect.bottom + gap), Math.max(pad, winH - menuH - pad)));
          menu.style.left = `${left}px`;
          menu.style.top = `${top}px`;
          menu.style.transformOrigin = openAbove ? 'bottom left' : 'top left';
        };

        const paintMenu = () => {
          const facets = facetsFn(songs);
          if (menuPage === 'rating') {
            menu.innerHTML = `
              <button type="button" class="filter-menu-row" data-fm-page="main" role="menuitem"><svg class="ic" aria-hidden="true"><use href="#pi-back"/></svg><span class="filter-menu-label">Back</span></button>
              <div class="filter-menu-sep" role="separator"></div>
              ${[5, 4, 3, 2, 1].map(stars => {
                const label = stars === 5 ? '5 stars' : `${stars}+ stars`;
                return `<button type="button" class="filter-menu-row" data-fm-key="rating" data-fm-val="${stars}" role="menuitem"><span class="filter-menu-label">${label}</span>${checkMark(filterRules.rating === stars)}</button>`;
              }).join('')}`;
          } else if (menuPage === 'genre') {
            menu.innerHTML = `
              <button type="button" class="filter-menu-row" data-fm-page="main" role="menuitem"><svg class="ic" aria-hidden="true"><use href="#pi-back"/></svg><span class="filter-menu-label">Back</span></button>
              <div class="filter-menu-sep" role="separator"></div>
              ${facets.genres.map(g => (
                `<button type="button" class="filter-menu-row" data-fm-key="genre" data-fm-val="${safeEsc(g)}" role="menuitem"><span class="filter-menu-label">${safeEsc(g)}</span>${checkMark(filterRules.genre === g)}</button>`
              )).join('')}`;
          } else if (menuPage === 'year') {
            menu.innerHTML = `
              <button type="button" class="filter-menu-row" data-fm-page="main" role="menuitem"><svg class="ic" aria-hidden="true"><use href="#pi-back"/></svg><span class="filter-menu-label">Back</span></button>
              <div class="filter-menu-sep" role="separator"></div>
              ${facets.decades.map(dec => (
                `<button type="button" class="filter-menu-row" data-fm-key="decade" data-fm-val="${dec}" role="menuitem"><span class="filter-menu-label">${dec}s</span>${checkMark(filterRules.decade === dec)}</button>`
              )).join('')}`;
          } else {
            menu.innerHTML = `
              <div class="filter-menu-title">Added</div>
              <button type="button" class="filter-menu-row" data-fm-key="added" data-fm-val="week" role="menuitem"><span class="filter-menu-label">In the last week</span>${checkMark(filterRules.added === 'week')}</button>
              <button type="button" class="filter-menu-row" data-fm-key="added" data-fm-val="month" role="menuitem"><span class="filter-menu-label">In the last month</span>${checkMark(filterRules.added === 'month')}</button>
              <button type="button" class="filter-menu-row" data-fm-key="added" data-fm-val="year" role="menuitem"><span class="filter-menu-label">In the last year</span>${checkMark(filterRules.added === 'year')}</button>
              <div class="filter-menu-sep" role="separator"></div>
              <div class="filter-menu-title">Played</div>
              <button type="button" class="filter-menu-row" data-fm-key="played" data-fm-val="never" role="menuitem"><span class="filter-menu-label">Never played</span>${checkMark(filterRules.played === 'never')}</button>
              <div class="filter-menu-sep" role="separator"></div>
              <button type="button" class="filter-menu-row" data-fm-key="favorites" data-fm-val="true" role="menuitem"><span class="filter-menu-label">Favorites</span>${checkMark(Boolean(filterRules.favorites))}</button>
              <button type="button" class="filter-menu-row" data-fm-key="lossless" data-fm-val="true" role="menuitem"><span class="filter-menu-label">Lossless</span>${checkMark(Boolean(filterRules.lossless))}</button>
              <div class="filter-menu-sep" role="separator"></div>
              <button type="button" class="filter-menu-row" data-fm-page="rating" role="menuitem"><span class="filter-menu-label">Rating</span>${moreMark}</button>
              <button type="button" class="filter-menu-row" data-fm-page="genre" role="menuitem"${facets.genres.length ? '' : ' disabled'}><span class="filter-menu-label">Genre</span>${moreMark}</button>
              <button type="button" class="filter-menu-row" data-fm-page="year" role="menuitem"${facets.decades.length ? '' : ' disabled'}><span class="filter-menu-label">Year</span>${moreMark}</button>`;
          }
          if (menu.isConnected || menu.parentNode) positionMenu();
        };

        paintMenu();
        doc.body.appendChild(menu);
        anchorBtn.setAttribute('aria-expanded', 'true');
        positionMenu();

        const onOutsideClick = ev => {
          if (!menu.contains(ev.target) && !anchorBtn.contains(ev.target)) closeThis();
        };
        const onWindowResize = () => closeThis();

        const closeThis = () => {
          if (ui.closeSongsFilterMenu === closeThis) ui.closeSongsFilterMenu = null;
          doc.removeEventListener('click', onOutsideClick);
          window?.removeEventListener?.('resize', onWindowResize);
          anchorBtn.setAttribute('aria-expanded', 'false');
          menu.remove();
        };

        menu.addEventListener('click', ev => {
          ev.stopPropagation();
          const row = ev.target?.closest?.('.filter-menu-row');
          if (!row || row.disabled) return;
          if (row.dataset.fmPage) {
            menuPage = row.dataset.fmPage;
            paintMenu();
            menu.querySelector('.filter-menu-row:not(:disabled)')?.focus?.();
            return;
          }
          const key = row.dataset.fmKey;
          const rawVal = row.dataset.fmVal;
          if (!key) return;
          if (key === 'favorites' || key === 'lossless') toggleRule(key, true);
          else if (key === 'rating' || key === 'decade') toggleRule(key, Number(rawVal));
          else toggleRule(key, rawVal);
        });

        menu.addEventListener('keydown', ev => {
          if (ev.key === 'Escape') {
            ev.preventDefault();
            ev.stopPropagation();
            closeThis();
            anchorBtn.focus?.();
            return;
          }
          const rows = Array.from(menu.querySelectorAll('.filter-menu-row:not(:disabled)'));
          if (!rows.length) return;
          const idx = rows.indexOf(doc.activeElement);
          if (ev.key === 'ArrowDown') {
            ev.preventDefault();
            ev.stopPropagation();
            rows[idx >= 0 ? (idx + 1) % rows.length : 0]?.focus?.();
          } else if (ev.key === 'ArrowUp') {
            ev.preventDefault();
            ev.stopPropagation();
            rows[idx > 0 ? idx - 1 : rows.length - 1]?.focus?.();
          } else if (ev.key === 'Home') {
            ev.preventDefault();
            ev.stopPropagation();
            rows[0]?.focus?.();
          } else if (ev.key === 'End') {
            ev.preventDefault();
            ev.stopPropagation();
            rows[rows.length - 1]?.focus?.();
          } else if (ev.key === 'ArrowRight') {
            const cur = idx >= 0 ? rows[idx] : ev.target?.closest?.('.filter-menu-row');
            if (cur?.dataset?.fmPage && cur.dataset.fmPage !== 'main') {
              ev.preventDefault();
              ev.stopPropagation();
              menuPage = cur.dataset.fmPage;
              paintMenu();
              menu.querySelector('.filter-menu-row:not(:disabled)')?.focus?.();
            }
          } else if ((ev.key === 'ArrowLeft' || ev.key === 'Backspace') && menuPage !== 'main') {
            ev.preventDefault();
            ev.stopPropagation();
            const prevPage = menuPage;
            menuPage = 'main';
            paintMenu();
            const backTarget = menu.querySelector(`.filter-menu-row[data-fm-page="${prevPage}"]:not(:disabled)`)
              || menu.querySelector('.filter-menu-row:not(:disabled)');
            backTarget?.focus?.();
          }
        });

        doc.addEventListener('click', onOutsideClick);
        window?.addEventListener?.('resize', onWindowResize);

        ui.closeSongsFilterMenu = closeThis;
        menu.querySelector('.filter-menu-row:not(:disabled)')?.focus?.();
      };

      const mountSongsStage = animate => {
        closeFilterMenu();
        const sortOptions = [
          ['created', 'Recently added'],
          ['title', 'Title'],
          ['artist', 'Artist'],
          ['album', 'Album'],
          ['playCount', 'Most played'],
          ['rating', 'Highest rated'],
          ['duration', 'Duration'],
          ['year', 'Year'],
          ['default', 'Server order'],
        ].map(([k, l]) => `<option value="${k}"${k === ui.songsSort ? ' selected' : ''}>${l}</option>`).join('');

        const initDirLabel = ui.songsSort === 'created'
          ? (ui.songsDir === 'desc' ? 'Newest first (click to reverse)' : 'Oldest first (click to reverse)')
          : (ui.songsDir === 'desc' ? 'Sort ascending' : 'Sort descending');
        const initDirIcon = ui.songsDir === 'desc' ? 'pi-chev-down' : 'pi-chev-up';

        $('main-stage').innerHTML = `
          <header class="page-head">
            <div class="songs-page-top">
              <div class="songs-page-heading">
                <h1>Songs</h1>
                <p class="page-count songs-page-sub" id="songs-count"></p>
              </div>
              <div class="songs-page-actions">
                ${songs.length ? `<button type="button" class="btn btn-primary" data-play-detail="0"><svg class="ic"><use href="#pi-play"/></svg>Play</button>
                <button type="button" class="btn" data-shuffle-detail="1"><svg class="ic"><use href="#pi-shuffle"/></svg>Shuffle</button>
                <button type="button" class="btn btn-ghost" id="btn-shuffle-library"><svg class="ic"><use href="#pi-shuffle"/></svg>Shuffle library</button>` : ''}
                <button type="button" class="icon-btn songs-sort-dir" id="songs-refresh" aria-label="Refresh songs" title="Refresh library">
                  <svg class="ic" viewBox="0 0 24 24" aria-hidden="true"><g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 1 1-2.64-6.36"/><polyline points="21 3 21 9 15 9"/></g></svg>
                </button>
              </div>
            </div>
            ${libraryTabs('songs')}
            ${songs.length ? `<div class="page-controls songs-controls filter-bar">
              <div class="filter-field">
                <svg class="ic filter-field-ic" aria-hidden="true"><use href="#pi-filter"/></svg>
                <input type="search" id="songs-filter-input" class="filter-field-input" placeholder="Filter these songs" aria-label="Filter these songs" autocomplete="off" />
                <button type="button" class="filter-field-clear" id="songs-filter-clear" aria-label="Clear filter text" hidden>
                  <svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg>
                </button>
              </div>
              <div class="filter-pills" id="songs-filter-pills"></div>
              <button type="button" class="filter-text-action" id="songs-add-filter" aria-haspopup="menu" aria-expanded="false">
                <svg class="ic" aria-hidden="true"><use href="#pi-plus"/></svg>
                <span>Add filter</span>
              </button>
              <button type="button" class="filter-text-action" id="songs-clear-filters" hidden>Clear all</button>
              <div class="filter-bar-sort">
                <div class="songs-sort-group">
                  <label class="sort-wrap"><span class="sr-only">Sort songs</span><select class="sort-select" id="songs-sort-select">${sortOptions}</select></label>
                  <button type="button" class="icon-btn songs-sort-dir" id="songs-sort-dir" aria-label="${safeEsc(initDirLabel)}" title="${safeEsc(initDirLabel)}"${ui.songsSort === 'default' ? ' hidden' : ''}>
                    <svg class="ic" aria-hidden="true"><use href="#${initDirIcon}"/></svg>
                  </button>
                </div>
              </div>
            </div>` : ''}
          </header>
          <div id="octo-upgrade-slot" data-upgrade-variant="compact" hidden></div>
          <div class="songs-sheet">
            <div class="songs-col-head" id="songs-col-head" hidden></div>
            <section class="track-table" id="songs-table"></section>
          </div>
          <div class="load-more" id="songs-load-more"></div>`;

        renderList();
        if (typeof syncUpgradePromo === 'function') syncUpgradePromo();
        if (animate && typeof animateStage === 'function') animateStage();

        const filterInput = $('songs-filter-input');
        if (filterInput) {
          filterInput.addEventListener('input', () => {
            if (nonce !== ui.viewNonce) return;
            filterText = filterInput.value || '';
            renderLimit = renderStep;
            renderList();
          });
          filterInput.addEventListener('keydown', ev => {
            if (ev.key === 'Escape' && filterText) {
              ev.preventDefault();
              ev.stopPropagation();
              filterText = '';
              filterInput.value = '';
              renderLimit = renderStep;
              renderList();
            }
          });
        }

        const filterClearBtn = $('songs-filter-clear');
        if (filterClearBtn) {
          filterClearBtn.addEventListener('click', () => {
            if (nonce !== ui.viewNonce) return;
            filterText = '';
            if (filterInput) {
              filterInput.value = '';
              filterInput.focus?.();
            }
            renderLimit = renderStep;
            renderList();
          });
        }

        const pillsHost = $('songs-filter-pills');
        if (pillsHost) {
          pillsHost.addEventListener('click', ev => {
            if (nonce !== ui.viewNonce) return;
            const pill = ev.target?.closest?.('[data-remove-filter]');
            if (!pill) return;
            delete filterRules[pill.dataset.removeFilter];
            renderLimit = renderStep;
            renderList();
          });
        }

        const addFilterBtn = $('songs-add-filter');
        if (addFilterBtn) {
          addFilterBtn.addEventListener('click', ev => {
            if (nonce !== ui.viewNonce) return;
            ev.stopPropagation();
            openFilterMenu(addFilterBtn);
          });
        }

        const sortSelect = $('songs-sort-select');
        if (sortSelect) {
          sortSelect.addEventListener('change', () => {
            if (nonce !== ui.viewNonce) return;
            const key = sortSelect.value || 'created';
            ui.songsSort = key;
            ui.songsDir = descDefaultKeys.has(key) ? 'desc' : 'asc';
            renderLimit = renderStep;
            renderList();
          });
        }

        const sortDirBtn = $('songs-sort-dir');
        if (sortDirBtn) {
          sortDirBtn.addEventListener('click', () => {
            if (nonce !== ui.viewNonce || ui.songsSort === 'default') return;
            ui.songsDir = ui.songsDir === 'asc' ? 'desc' : 'asc';
            renderLimit = renderStep;
            renderList();
          });
        }

        const clearBtn = $('songs-clear-filters');
        if (clearBtn) {
          clearBtn.addEventListener('click', () => {
            if (nonce !== ui.viewNonce) return;
            clearAllFilters();
          });
        }

        const tableEl = $('songs-table');
        if (tableEl) {
          tableEl.addEventListener('click', ev => {
            if (nonce !== ui.viewNonce) return;
            if (ev.target?.closest?.('[data-clear-song-filters]')) clearAllFilters();
            if (ev.target?.closest?.('[data-scan-show-now]')) {
              if (typeof stopInitialLibraryScanWatch === 'function') stopInitialLibraryScanWatch();
              if (cache) cache.songs = null;
              showSongs({ updateHash: false, forceRefresh: true });
            }
          });
        }

        const colHead = $('songs-col-head');
        if (colHead) {
          colHead.addEventListener('click', ev => {
            if (nonce !== ui.viewNonce) return;
            const btn = ev.target?.closest?.('[data-songs-col]');
            if (!btn) return;
            const key = btn.dataset.songsCol;
            if (key === 'default') {
              ui.songsSort = 'created';
              ui.songsDir = 'desc';
            } else if (ui.songsSort === key) {
              ui.songsDir = ui.songsDir === 'asc' ? 'desc' : 'asc';
            } else {
              ui.songsSort = key;
              ui.songsDir = descDefaultKeys.has(key) ? 'desc' : 'asc';
            }
            renderLimit = renderStep;
            renderList();
          });
        }

        const refreshBtn = $('songs-refresh');
        if (refreshBtn) {
          refreshBtn.addEventListener('click', () => {
            if (nonce !== ui.viewNonce) return;
            showSongs({ updateHash: false, forceRefresh: true });
          });
        }

        const shuffleLibBtn = $('btn-shuffle-library');
        if (shuffleLibBtn) {
          shuffleLibBtn.addEventListener('click', async () => {
            if (nonce !== ui.viewNonce || shuffleLibBtn.disabled) return;
            shuffleLibBtn.disabled = true;
            try {
              const randomSongs = await client.getRandomSongs(100);
              if (nonce !== ui.viewNonce) return;
              if (!randomSongs || !randomSongs.length) {
                toast('No songs in your library yet.');
                return;
              }
              const msg = `Shuffling ${randomSongs.length} library tracks.`;
              if (typeof playTracksWithUndo === 'function') {
                const toasted = playTracksWithUndo(randomSongs, 0, { toastMessage: msg });
                if (!toasted) toast(msg, 'info', { track: randomSongs[0] });
              } else {
                toast(msg);
              }
            } catch (err) {
              if (nonce === ui.viewNonce) toast(err.message, 'error');
            } finally {
              if (nonce === ui.viewNonce) shuffleLibBtn.disabled = false;
            }
          });
        }

        const moreHost = $('songs-load-more');
        if (moreHost) {
          moreHost.addEventListener('click', ev => {
            if (!ev.target.closest('#btn-load-more-songs')) return;
            appendMoreRows();
          });
        }
        if (!songs.length && initialScanStatus?.scanning && typeof watchInitialLibraryScan === 'function') {
          watchInitialLibraryScan(nonce, () => {
            if (cache) cache.songs = null;
            showSongs({ updateHash: false, forceRefresh: true });
          });
        }
      };

      const cached = !forceRefresh && cache?.songs && !cache.songs.fallback && (cache.songs.songs || []).length > 0 ? cache.songs : null;
      if (cached) {
        songs = cached.songs || [];
        complete = cached.complete !== false;
        usedFallback = false;
        mountSongsStage(true);
        if (Date.now() - cached.ts > ttl && !cache.songsInFlight) {
          const prevSig = songsSig(songs);
          const prevCount = songs.length;
          loadClassicSongsCatalog({ concurrency: 1, signal }).then(fresh => {
            if (nonce !== ui.viewNonce || fresh.fallback) return;
            if (songsSig(fresh.songs) !== prevSig) {
              songs = fresh.songs || [];
              complete = fresh.complete !== false;
              usedFallback = false;
              if (prevCount === 0 && songs.length > 0) {
                mountSongsStage(false);
              } else {
                renderList();
              }
            }
          }).catch(() => {});
        }
        return;
      }

      const stageEl = $('main-stage');
      if (stageEl) {
        stageEl.innerHTML = `
          <header class="page-head">
            <h1>Library</h1>
            ${libraryTabs('songs')}
          </header>
          <div class="state-card is-loading">
            <div class="state-mark" aria-hidden="true"></div>
            <p id="songs-loading-status" role="status">Loading library…</p>
          </div>`;
      }

      try {
        const result = await loadClassicSongsCatalog({
          concurrency: 2,
          signal,
          force: forceRefresh,
          onProgress: loaded => {
            if (nonce !== ui.viewNonce) return;
            const statusEl = $('songs-loading-status');
            if (statusEl && loaded > 0) {
              statusEl.textContent = `Loading library… ${loaded.toLocaleString('en-US')} ${loaded === 1 ? 'song' : 'songs'}`;
            }
          },
        });
        if (nonce !== ui.viewNonce) return;
        songs = result.songs || [];
        complete = result.complete !== false;
        usedFallback = Boolean(result.fallback);
        initialScanStatus = null;
        if (!songs.length && typeof client.getScanStatus === 'function') {
          const reqOpts = signal ? { signal } : {};
          const st = await client.getScanStatus(reqOpts).catch(() => null);
          if (nonce !== ui.viewNonce) return;
          if (st?.scanning) {
            initialScanStatus = st;
            if (cache && cache.songs && !(cache.songs.songs || []).length) {
              cache.songs = null;
            }
          }
        }
        mountSongsStage(true);
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showSongs({ updateHash: false, forceRefresh: true }));
      }
    }

    async function showAlbums(sort = ui.albumSort, { updateHash = true, append = false, route = null } = {}) {
      if (!append && manageTakesRoute(route || { name: 'albums' }, { updateHash })) return;
      const nonce = append ? ui.viewNonce : ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      ui.view = 'albums';
      const sorts = [
        { key: 'newest', label: 'Recently added' },
        { key: 'recent', label: 'Recently played' },
        { key: 'frequent', label: 'Most played' },
        { key: 'alphabeticalByName', label: 'A to Z' },
        { key: 'alphabeticalByArtist', label: 'By artist' },
        { key: 'starred', label: 'Favorites' },
        { key: 'random', label: 'Random' },
      ];
      const validSorts = new Set(sorts.map(s => s.key));
      const sortKey = validSorts.has(sort) ? sort : 'newest';
      ui.albumSort = sortKey;
      const cacheMap = typeof viewCache !== 'undefined' && viewCache?.albums ? viewCache.albums : null;
      const maxCachedAlbums = typeof ALBUMS_CACHE_CAP === 'number' && ALBUMS_CACHE_CAP > 0 ? ALBUMS_CACHE_CAP : 500;
      const ttl = typeof CACHE_TTL !== 'undefined' ? CACHE_TTL.albums : 60000;
      const reqOpts = signal ? { signal } : {};
      const storeAlbumCache = (items, hasMore) => {
        if (!cacheMap || (typeof client.isSignedIn === 'function' && !client.isSignedIn())) return;
        if (!Array.isArray(items) || items.length === 0) {
          cacheMap.delete(sortKey);
          return;
        }
        const capped = items.length > maxCachedAlbums ? items.slice(0, maxCachedAlbums) : items;
        cacheMap.set(sortKey, {
          items: capped,
          hasMore: Boolean(hasMore) || items.length > maxCachedAlbums,
          ts: Date.now(),
        });
      };
      const safeEsc = typeof esc === 'function' ? esc : v => String(v ?? '');
      const albumsSig = list => (list || []).map(a => a.id).join(',');
      let currentHasMore = false;
      let initialScanStatus = null;

      const matchAlbum = (album, term) => {
        if (!term) return true;
        const hay = `${album.name || album.title || ''} ${album.artist || ''} ${album.genre || ''} ${album.year || ''}`.toLowerCase();
        return hay.includes(term);
      };

      const renderAlbumsGrid = () => {
        const count = ui.albumsLoaded.length;
        const term = (ui.albumsFilter || '').trim().toLowerCase();
        const visible = term ? ui.albumsLoaded.filter(a => matchAlbum(a, term)) : ui.albumsLoaded;
        const countEl = $('albums-count');
        if (countEl) {
          if (!count) {
            countEl.textContent = '';
          } else if (term) {
            countEl.textContent = `${visible.length} of ${count}${currentHasMore ? '+' : ''} albums`;
          } else {
            countEl.textContent = `${count}${currentHasMore ? '+' : ''} ${count === 1 ? 'album' : 'albums'}`;
          }
        }
        const gridHost = $('albums-grid-host');
        if (gridHost) {
          if (!count) {
            if (ui.albumSort !== 'starred' && initialScanStatus?.scanning && typeof renderScanningLibraryCard === 'function') {
              gridHost.innerHTML = renderScanningLibraryCard(initialScanStatus);
            } else {
              gridHost.innerHTML = stateCard(
                ui.albumSort === 'starred' ? 'No favorite albums yet' : 'No albums here yet',
                ui.albumSort === 'starred'
                  ? 'Heart an album and it shows up under this sort.'
                  : 'Try another sort, or scan your music folder from the admin dashboard.',
                { icon: ui.albumSort === 'starred' ? 'pi-heart' : 'pi-disc' },
              );
            }
          } else if (!visible.length) {
            gridHost.innerHTML = stateCard('No matching albums', 'Try a different word, or clear the filter to see loaded albums.', { icon: 'pi-search' });
          } else {
            gridHost.innerHTML = `<div class="album-grid">${visible.map(albumCardHtml).join('')}</div>${currentHasMore ? '<div class="load-more"><button type="button" class="btn btn-ghost" id="btn-load-more-albums">Show more albums</button></div>' : ''}`;
          }
        }
      };

      const mountAlbumsStage = (items, hasMore, animate) => {
        ui.albumsLoaded = items;
        ui.albumOffset = items.length;
        currentHasMore = Boolean(hasMore);
        const pills = sorts.map(s => (
          `<button type="button" class="pill${s.key === ui.albumSort ? ' active' : ''}" data-album-sort="${safeEsc(s.key)}" aria-pressed="${s.key === ui.albumSort}">${safeEsc(s.label)}</button>`
        )).join('');
        const options = sorts.map(s => (
          `<option value="${safeEsc(s.key)}"${s.key === ui.albumSort ? ' selected' : ''}>${safeEsc(s.label)}</option>`
        )).join('');
        const count = ui.albumsLoaded.length;
        const filterVal = ui.albumsFilter || '';

        $('main-stage').innerHTML = `
          <header class="page-head">
            <h1>Library</h1>
            ${libraryTabs('albums')}
            <div class="page-controls">
              <div class="pill-bar is-sort" role="group" aria-label="Sort albums">${pills}</div>
              <label class="sort-wrap"><span class="sr-only">Sort albums</span><select class="sort-select" data-album-sort-select>${options}</select></label>
              ${count ? `<input type="search" id="albums-filter-input" class="inline-filter" placeholder="Filter loaded albums…" aria-label="Filter loaded albums" autocomplete="off" value="${safeEsc(filterVal)}" />` : ''}
              <span class="spacer"></span>
              <span class="page-count" id="albums-count"></span>
            </div>
          </header>
          <div id="octo-upgrade-slot" data-upgrade-variant="compact" hidden></div>
          <div id="albums-grid-host"></div>`;

        renderAlbumsGrid();
        if (!count && ui.albumSort !== 'starred' && initialScanStatus?.scanning) {
          const showNowBtn = $('btn-scan-show-now');
          if (showNowBtn) {
            showNowBtn.addEventListener('click', () => {
              if (nonce !== ui.viewNonce) return;
              if (typeof stopInitialLibraryScanWatch === 'function') stopInitialLibraryScanWatch();
              if (cacheMap) cacheMap.delete(sortKey);
              showAlbums(sortKey, { updateHash: false });
            });
          }
          if (typeof watchInitialLibraryScan === 'function') {
            watchInitialLibraryScan(nonce, () => {
              if (cacheMap) cacheMap.delete(sortKey);
              showAlbums(sortKey, { updateHash: false });
            });
          }
        }
        const filterInput = $('albums-filter-input');
        if (filterInput) {
          filterInput.addEventListener('input', () => {
            if (nonce !== ui.viewNonce) return;
            ui.albumsFilter = filterInput.value || '';
            renderAlbumsGrid();
          });
        }
        if (typeof syncUpgradePromo === 'function') syncUpgradePromo();
        if (animate && typeof animateStage === 'function') animateStage();
      };

      if (!append) {
        ui.albumsFilter = '';
        if (updateHash) pushHash(`#/albums?sort=${encodeURIComponent(sortKey)}`);
        setNavActive('albums');
        const rawCached = cacheMap ? cacheMap.get(sortKey) : null;
        const cached = rawCached && Array.isArray(rawCached.items) && rawCached.items.length > 0 ? rawCached : null;
        if (cached) {
          mountAlbumsStage(cached.items || [], cached.hasMore, true);
          if (Date.now() - cached.ts > ttl) {
            const prevSig = albumsSig(cached.items);
            const prevCount = (cached.items || []).length;
            const revalidateSize = Math.min(maxCachedAlbums, Math.max(ALBUMS_PAGE_SIZE, prevCount));
            client.getAlbumList2(sortKey, revalidateSize, 0, reqOpts).then(batch => {
              const nextHasMore = batch.length >= revalidateSize && sortKey !== 'random';
              storeAlbumCache(batch, nextHasMore);
              if (nonce !== ui.viewNonce) return;
              if (albumsSig(batch) !== prevSig) {
                if (prevCount === 0 && batch.length > 0) {
                  mountAlbumsStage(batch, nextHasMore, false);
                } else {
                  ui.albumsLoaded = batch;
                  ui.albumOffset = batch.length;
                  currentHasMore = nextHasMore;
                  renderAlbumsGrid();
                }
              }
            }).catch(() => {});
          }
          return;
        }
        ui.albumOffset = 0;
        ui.albumsLoaded = [];
        setLoading('Loading albums…');
      }

      try {
        const batch = await client.getAlbumList2(sortKey, ALBUMS_PAGE_SIZE, ui.albumOffset, reqOpts);
        if (nonce !== ui.viewNonce) return;
        const nextItems = append ? ui.albumsLoaded.concat(batch) : batch;
        const nextHasMore = batch.length === ALBUMS_PAGE_SIZE && sortKey !== 'random';
        initialScanStatus = null;
        if (!append && nextItems.length === 0 && sortKey !== 'starred' && typeof client.getScanStatus === 'function') {
          const st = await client.getScanStatus(reqOpts).catch(() => null);
          if (nonce !== ui.viewNonce) return;
          if (st?.scanning) initialScanStatus = st;
        }
        if (initialScanStatus?.scanning || nextItems.length === 0) {
          if (cacheMap) cacheMap.delete(sortKey);
        } else {
          storeAlbumCache(nextItems, nextHasMore);
        }
        mountAlbumsStage(nextItems, nextHasMore, !append);
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showAlbums(ui.albumSort, { updateHash: false }));
      }
    }

    async function showAlbumDetail(albumId, { updateHash = true, preloaded = null, fillInTries = 0 } = {}) {
      const nonce = ++ui.viewNonce;
      const signal = !preloaded && typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      const reqOpts = signal ? { signal } : {};
      ui.view = 'album';
      if (updateHash) pushHash(`#/album/${encodeURIComponent(albumId)}`);
      if (!preloaded) setLoading('Loading album…', 'detail');
      try {
        const album = preloaded || await client.getAlbum(albumId, reqOpts);
        if (nonce !== ui.viewNonce) return;
        if (!album) { setError('Album not found.'); return; }
        const songs = album.song || [];
        ui.detailAlbum = album;
        ui.detailSongs = songs;
        const totalDur = songs.reduce((acc, s) => acc + (Number(s.duration) || 0), 0);
        const firstCodec = formatCodecBadge(songs[0]);
        const artId = album.coverArt || album.id;
        applyPageLight(doc, client.coverArtUrl(artId, 160));

        const discs = new Set(songs.map(s => Number(s.discNumber) || 1));
        const multiDisc = discs.size > 1;
        let lastDisc = null;
        const rows = songs.map((s, idx) => {
          let prefix = '';
          const d = Number(s.discNumber) || 1;
          if (multiDisc && d !== lastDisc) {
            lastDisc = d;
            prefix = `<div class="disc-header">Disc ${d}</div>`;
          }
          return prefix + trackRowHtml(s, idx, { showThumb: false, showNumber: true, hideAlbum: true, useListIndex: false, albumArtist: album.artist || '' });
        }).join('');

        const discCount = discs.size;
        const songCount = `${songs.length} ${songs.length === 1 ? 'song' : 'songs'}`;
        const colophon = [
          album.year ? ['Released', String(album.year)] : null,
          ['Length', totalDur > 0 ? `${songCount}, ${fmtTotalDuration(totalDur)}` : songCount],
          multiDisc ? ['Discs', String(discCount)] : null,
          firstCodec ? ['Format', firstCodec, 'badge-format'] : null,
        ].filter(Boolean);
        const eyebrow = [album.genre, album.year ? String(album.year) : ''].filter(Boolean).join(' · ') || 'Album';
        const detailAlbumName = album.name || album.title || '';
        const detailAlbumArtist = album.artist || '';
        const missingExternalSongs = songs.filter(isExternalLive);
        const albumIsExternal = isExternalLive(album);
        const isPartialLocalAlbum = !albumIsExternal && missingExternalSongs.length > 0;
        const missingTrackIds = isPartialLocalAlbum
          ? missingExternalSongs.map(s => String(s.id || '')).filter(Boolean)
          : [];
        const existingTrackedIds = !albumIsExternal ? (acq.albumTracks.get(String(album.id || '')) || []) : [];
        const activeMissingIds = missingTrackIds.length > 0 ? missingTrackIds : existingTrackedIds;
        const albumShowAdd = albumIsExternal || activeMissingIds.length > 0 || albumNeedsLibraryAdd(album);
        const defaultDetailLabel = isPartialLocalAlbum
          ? (missingTrackIds.length === 1 ? 'Add missing song' : `Add ${missingTrackIds.length} missing songs`)
          : 'Add to library';
        const rawAlbumAddEntry = albumShowAdd
          ? findAlbumAcquisition(album.id, detailAlbumName, detailAlbumArtist, activeMissingIds)
          : null;
        const albumAddEntry = rawAlbumAddEntry
          && rawAlbumAddEntry.phase === 'done'
          && albumIsExternal
          && missingExternalSongs.length > 0
          && !acq.phases.has(String(album.id || ''))
          ? null
          : rawAlbumAddEntry;
        const albumAddPhase = albumAddEntry?.phase || 'none';
        const albumAddTitle = albumAddPhase === 'none' ? defaultDetailLabel : phaseLabel(albumAddEntry);
        const albumAddCls = albumAddPhase !== 'none'
          ? ` is-${albumAddPhase}${isInFlightPhase(albumAddPhase) ? ' is-busy' : ''}`
          : '';
        const missingAttr = activeMissingIds.length > 0
          ? ` data-add-library-missing-tracks="${esc(activeMissingIds.join(','))}"`
          : '';
        const defaultLabelAttr = defaultDetailLabel !== 'Add to library'
          ? ` data-default-label="${esc(defaultDetailLabel)}"`
          : '';
        const albumAddSig = `detail:${albumAddPhase}:${albumAddEntry?.progress ?? ''}:${albumAddEntry?.error ?? ''}:${defaultDetailLabel}`;
        const detailAddAlbumBtn = albumShowAdd
          ? `<button type="button" class="btn detail-add-btn${albumAddCls}" id="btn-detail-add-album" data-add-library-album="${esc(album.id)}"${missingAttr}${defaultLabelAttr} data-album-name="${esc(detailAlbumName)}" data-album-artist="${esc(detailAlbumArtist)}" data-render-sig="${esc(albumAddSig)}" aria-label="${esc(albumAddTitle)}" title="${esc(albumAddTitle)}">${renderDetailAddAlbumContent(albumAddEntry, defaultDetailLabel)}</button>`
          : '';
        const canManageAlbum = Boolean(typeof capabilities !== 'undefined' && capabilities?.current?.()?.canManage && !albumIsExternal);
        const albumManageBtns = canManageAlbum
          ? `<button type="button" class="btn btn-ghost in-more" data-edit-album-tags="${esc(album.id)}"><svg class="ic" aria-hidden="true"><use href="#pi-pencil"/></svg>Edit tags</button>
             <button type="button" class="btn btn-ghost in-more" data-edit-album-cover="${esc(album.id)}"><svg class="ic" aria-hidden="true"><use href="#pi-image"/></svg>Fix cover</button>`
          : '';
        $('main-stage').innerHTML = `
          <div class="detail-hero-bg" aria-hidden="true"></div>
          <button type="button" class="back-btn" data-go-back="albums"><svg class="ic"><use href="#pi-back"/></svg>Back</button>
          <section class="album-layout">
            <aside class="album-side">
              <div class="detail-art">${artImgTag(artId, 600)}</div>
              <dl class="colophon">${colophon.map(([k, v, cls]) => `<div${cls ? ` class="${cls}"` : ''}><dt>${esc(k)}</dt><dd>${esc(v)}</dd></div>`).join('')}</dl>
            </aside>
            <div class="album-main">
              <header class="detail-info">
                <div class="detail-eyebrow">${esc(eyebrow)}</div>
                <h1>${esc(album.name || album.title || 'Untitled Album')}</h1>
                <div class="detail-byline">
                  ${album.artistId
                    ? `<button type="button" class="detail-artist-link" data-open-artist="${esc(album.artistId)}">${esc(album.artist || 'Unknown artist')}</button>`
                    : `<strong>${esc(album.artist || 'Unknown artist')}</strong>`}
                </div>
                <div class="detail-actions">
                  <button type="button" class="btn btn-primary" data-play-detail="0"><svg class="ic"><use href="#pi-play"/></svg>Play</button>
                  <button type="button" class="btn" data-shuffle-detail="1"><svg class="ic"><use href="#pi-shuffle"/></svg>Shuffle</button>
                  ${albumIsExternal ? '' : detailHeartHtml('album', album)}
                  ${pageMoreHtml()}
                  <button type="button" class="btn in-more" data-album-radio="${esc(album.name || album.title || 'Album')}"><svg class="ic"><use href="#pi-radio"/></svg>Start radio</button>
                  ${ui.supportsRadioDiscovery ? `<button type="button" class="btn in-more" data-album-discovery-radio="${esc(album.name || album.title || 'Album')}"><svg class="ic"><use href="#pi-signal"/></svg>Discovery radio</button>` : ''}
                  ${detailAddAlbumBtn}
                  ${albumManageBtns}
                  <button type="button" class="btn btn-icon-sm in-more" data-enqueue-detail="1" aria-label="Add to queue" title="Add to queue"><svg class="ic"><use href="#pi-queue"/></svg><span class="btn-label">Add to queue</span></button>
                  ${ui.userProfile?.shareRole !== false ? `<button type="button" class="btn btn-icon-sm in-more" data-share-detail="${esc(album.name || 'Shared Album')}" aria-label="Share" title="Share"><svg class="ic"><use href="#pi-share"/></svg><span class="btn-label">Share</span></button>` : ''}
                </div>
              </header>
              <section class="track-table">${rows || stateCard('This album has no songs', 'Its files may have moved. A fresh library scan picks them up again.', { icon: 'pi-disc' })}</section>
            </div>
          </section>`;
        if (!preloaded && typeof animateStage === 'function') animateStage();
        if (album.octoFillInPending && fillInTries < ALBUM_FILL_IN_TRIES) {
          followAlbumFillIn(albumId, nonce, fillInTries + 1, songs.length);
        }
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showAlbumDetail(albumId, { updateHash: false }));
      }
    }

    const ALBUM_FILL_IN_TRIES = 5;
    const ALBUM_FILL_IN_GAP_MS = 700;

    function followAlbumFillIn(albumId, nonce, tries, shownSongs) {
      setTimeout(async () => {
        if (nonce !== ui.viewNonce) return;
        let album = null;
        try {
          album = await client.getAlbum(albumId);
        } catch {
          return;
        }
        if (nonce !== ui.viewNonce || !album) return;
        if ((album.song || []).length !== shownSongs) {
          showAlbumDetail(albumId, { updateHash: false, preloaded: album, fillInTries: tries });
        } else if (album.octoFillInPending && tries < ALBUM_FILL_IN_TRIES) {
          followAlbumFillIn(albumId, nonce, tries + 1, shownSongs);
        }
      }, ALBUM_FILL_IN_GAP_MS);
    }

    async function showArtists({ updateHash = true, route = null } = {}) {
      if (manageTakesRoute(route || { name: 'artists' }, { updateHash })) return;
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      const reqOpts = signal ? { signal } : {};
      ui.view = 'artists';
      if (updateHash) pushHash('#/artists');
      setNavActive('artists');

      const cache = typeof viewCache !== 'undefined' ? viewCache : null;
      const ttl = typeof CACHE_TTL !== 'undefined' ? CACHE_TTL.artists : 120000;
      const safeEsc = typeof esc === 'function' ? esc : v => String(v ?? '');
      const sortArtistsFn = typeof sortClassicArtists === 'function' ? sortClassicArtists : list => list.slice();
      if (!ui.artistSort) ui.artistSort = 'az';
      let artists = [];
      let filterText = '';
      let initialScanStatus = null;
      const sorts = [
        { key: 'az', label: 'A to Z' },
        { key: 'za', label: 'Z to A' },
        { key: 'albums', label: 'Most albums' },
        { key: 'starred', label: 'Favorites' },
      ];
      const artistsSig = list => (list || []).map(a => `${a.id}:${a.albumCount || 0}:${a.starred ? 1 : 0}`).join(',');

      const renderArtists = () => {
        const activeSort = ui.artistSort || 'az';
        const term = filterText.trim().toLowerCase();
        const sorted = sortArtistsFn(artists, activeSort);
        const visible = term ? sorted.filter(a => String(a.name || '').toLowerCase().includes(term)) : sorted;
        const stage = $('main-stage');
        stage?.querySelectorAll?.('[data-artist-sort]')?.forEach(btn => {
          const on = btn.dataset.artistSort === activeSort;
          btn.classList?.toggle('active', on);
          btn.setAttribute?.('aria-pressed', String(on));
        });
        const sel = $('artists-sort-select');
        if (sel) sel.value = activeSort;
        const countEl = $('artists-count');
        if (countEl) {
          if (!artists.length) {
            countEl.textContent = '';
          } else if (term || activeSort === 'starred') {
            countEl.textContent = `${visible.length} of ${artists.length} ${artists.length === 1 ? 'artist' : 'artists'}`;
          } else {
            countEl.textContent = `${artists.length} ${artists.length === 1 ? 'artist' : 'artists'}`;
          }
        }
        const gridHost = $('artists-grid-host');
        if (gridHost) {
          if (!artists.length) {
            if (initialScanStatus?.scanning && typeof renderScanningLibraryCard === 'function') {
              gridHost.innerHTML = renderScanningLibraryCard(initialScanStatus);
            } else {
              gridHost.innerHTML = stateCard('No artists yet', 'Artists appear once a library scan finds music. Start one from the admin dashboard.', { icon: 'pi-users', action: `<a class="btn" href="${esc(adminHref())}">Open admin</a>` });
            }
          } else if (!visible.length) {
            gridHost.innerHTML = activeSort === 'starred' && !term
              ? stateCard('No favorite artists yet', 'Artists you heart in any Subsonic app show up here.', { icon: 'pi-heart' })
              : stateCard('No matching artists', 'Try a different word, or clear the filter to see all artists.', { icon: 'pi-search' });
          } else {
            gridHost.innerHTML = `<div class="artist-grid">${visible.map(a => artistCardHtml(a)).join('')}</div>`;
          }
        }
      };

      const mountArtistsStage = (list, animate) => {
        artists = list || [];
        const pills = sorts.map(s => (
          `<button type="button" class="pill${s.key === ui.artistSort ? ' active' : ''}" data-artist-sort="${safeEsc(s.key)}" aria-pressed="${s.key === ui.artistSort}">${safeEsc(s.label)}</button>`
        )).join('');
        const options = sorts.map(s => (
          `<option value="${safeEsc(s.key)}"${s.key === ui.artistSort ? ' selected' : ''}>${safeEsc(s.label)}</option>`
        )).join('');

        $('main-stage').innerHTML = `
          <header class="page-head">
            <h1>Library</h1>
            ${libraryTabs('artists')}
            ${artists.length ? `<div class="page-controls">
              <div class="pill-bar artists-sort-bar" id="artists-sort-bar" role="group" aria-label="Sort artists">${pills}</div>
              <label class="sort-wrap artists-sort-select-wrap"><span class="sr-only">Sort artists</span><select class="sort-select" id="artists-sort-select">${options}</select></label>
              <input type="search" id="artists-filter-input" class="inline-filter" placeholder="Filter artists…" aria-label="Filter artists" autocomplete="off" />
              <span class="spacer"></span>
              <span class="page-count" id="artists-count"></span>
            </div>` : ''}
          </header>
          <div id="octo-upgrade-slot" data-upgrade-variant="compact" hidden></div>
          <div id="artists-grid-host"></div>`;

        renderArtists();
        if (!artists.length && initialScanStatus?.scanning) {
          const showNowBtn = $('btn-scan-show-now');
          if (showNowBtn) {
            showNowBtn.addEventListener('click', () => {
              if (nonce !== ui.viewNonce) return;
              if (typeof stopInitialLibraryScanWatch === 'function') stopInitialLibraryScanWatch();
              if (cache) cache.artists = null;
              showArtists({ updateHash: false });
            });
          }
          if (typeof watchInitialLibraryScan === 'function') {
            watchInitialLibraryScan(nonce, () => {
              if (cache) cache.artists = null;
              showArtists({ updateHash: false });
            });
          }
        }
        const sortBar = $('artists-sort-bar');
        if (sortBar) {
          sortBar.addEventListener('click', ev => {
            if (nonce !== ui.viewNonce) return;
            const btn = ev.target?.closest?.('[data-artist-sort]');
            if (!btn) return;
            ui.artistSort = btn.dataset.artistSort || 'az';
            renderArtists();
          });
        }
        const sortSelect = $('artists-sort-select');
        if (sortSelect) {
          sortSelect.addEventListener('change', () => {
            if (nonce !== ui.viewNonce) return;
            ui.artistSort = sortSelect.value || 'az';
            renderArtists();
          });
        }
        const filterInput = $('artists-filter-input');
        if (filterInput) {
          filterInput.addEventListener('input', () => {
            if (nonce !== ui.viewNonce) return;
            filterText = filterInput.value || '';
            renderArtists();
          });
        }
        if (typeof syncUpgradePromo === 'function') syncUpgradePromo();
        if (animate && typeof animateStage === 'function') animateStage();
      };

      const cached = cache?.artists && Array.isArray(cache.artists.items) && cache.artists.items.length > 0 ? cache.artists : null;
      if (cached) {
        mountArtistsStage(cached.items, true);
        if (Date.now() - cached.ts > ttl) {
          const prevSig = artistsSig(cached.items);
          const prevCount = (cached.items || []).length;
          client.getArtists(reqOpts).then(fresh => {
            if (cache && (typeof client.isSignedIn !== 'function' || client.isSignedIn())) {
              cache.artists = Array.isArray(fresh) && fresh.length > 0 ? { items: fresh, ts: Date.now() } : null;
            }
            if (nonce !== ui.viewNonce) return;
            if (artistsSig(fresh) !== prevSig) {
              if (prevCount === 0 && fresh.length > 0) {
                mountArtistsStage(fresh, false);
              } else {
                artists = fresh;
                renderArtists();
              }
            }
          }).catch(() => {});
        }
        return;
      }

      setLoading('Loading artists…');
      try {
        const fresh = await client.getArtists(reqOpts);
        if (nonce !== ui.viewNonce) return;
        initialScanStatus = null;
        if (!fresh.length && typeof client.getScanStatus === 'function') {
          const st = await client.getScanStatus(reqOpts).catch(() => null);
          if (nonce !== ui.viewNonce) return;
          if (st?.scanning) initialScanStatus = st;
        }
        if (cache) {
          if (initialScanStatus?.scanning || !Array.isArray(fresh) || fresh.length === 0) {
            cache.artists = null;
          } else if (typeof client.isSignedIn !== 'function' || client.isSignedIn()) {
            cache.artists = { items: fresh, ts: Date.now() };
          }
        }
        mountArtistsStage(fresh, true);
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showArtists({ updateHash: false }));
      }
    }

    async function showArtistDetail(artistId, { updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      const reqOpts = signal ? { signal } : {};
      ui.view = 'artist';
      if (updateHash) pushHash(`#/artist/${encodeURIComponent(artistId)}`);
      setLoading('Loading artist…', 'detail');
      try {
        const artist = await client.getArtist(artistId, reqOpts);
        if (nonce !== ui.viewNonce) return;
        if (!artist) { setError('Artist not found.'); return; }
        const albums = artist.album || [];
        ui.detailArtist = artist;
        applyPageLight(doc, artist.coverArt ? client.coverArtUrl(artist.coverArt, 160) : '');
        const artistIsExternal = typeof isExternalLive === 'function' ? isExternalLive(artist) : false;
        const canManageArtist = Boolean(typeof capabilities !== 'undefined' && capabilities?.current?.()?.canManage && !artistIsExternal);
        const artistEditBtn = canManageArtist
          ? `<button type="button" class="btn btn-ghost in-more" data-edit-artist-pic="${esc(artist.id)}"><svg class="ic" aria-hidden="true"><use href="#pi-image"/></svg>Edit picture</button>`
          : '';
        const artistRadioBtns = albums.length
          ? `<button type="button" class="btn in-more" data-artist-radio="${esc(albums[0].id)}" data-artist-id="${esc(artist.id)}" data-artist-name="${esc(artist.name)}"><svg class="ic"><use href="#pi-radio"/></svg>Start radio</button>${ui.supportsRadioDiscovery ? `<button type="button" class="btn in-more" data-artist-discovery-radio="${esc(albums[0].id)}" data-artist-id="${esc(artist.id)}" data-artist-name="${esc(artist.name)}"><svg class="ic"><use href="#pi-signal"/></svg>Discovery radio</button>` : ''}`
          : '';
        const artistPlayBtns = albums.length
          ? `<button type="button" class="btn btn-primary phone-act" data-artist-play="0"><svg class="ic"><use href="#pi-play"/></svg>Play</button><button type="button" class="btn phone-act" data-artist-play="1"><svg class="ic"><use href="#pi-shuffle"/></svg>Shuffle</button>`
          : '';
        const artistEditAction = (artistRadioBtns || artistEditBtn)
          ? `<div class="detail-actions">${artistPlayBtns}${artistIsExternal ? '' : detailHeartHtml('artist', artist)}${pageMoreHtml()}${artistRadioBtns}${artistEditBtn}</div>`
          : '';
        const artistHeroBg = '<div class="detail-hero-bg" aria-hidden="true"></div>';
        $('main-stage').innerHTML = `
          <button type="button" class="back-btn" data-go-back="artists"><svg class="ic"><use href="#pi-back"/></svg>Back</button>
          <section class="detail-hero">
            ${artistHeroBg}
            <div class="detail-art is-round">${artImgTag(artist.coverArt, 400, `<span class="detail-art-initials">${esc(initials(artist.name))}</span>`)}</div>
            <div class="detail-info">
              <div class="detail-eyebrow">Artist</div>
              <h1>${esc(artist.name)}</h1>
              <div class="detail-meta"><span class="meta-chip" id="artist-album-count">${artistAlbumCount(albums)}</span></div>
              ${artistEditAction}
            </div>
          </section>
          <section class="shelf">
            <div class="shelf-head"><h2>Albums</h2></div>
            ${albums.length
              ? `<div class="album-grid" id="artist-album-grid">${albums.map(albumCardHtml).join('')}</div>`
              : stateCard('No albums for this artist', 'Their songs may sit on compilations instead.', { icon: 'pi-disc' })}
          </section>`;
        if (typeof animateStage === 'function') animateStage();
        if (artist.octoAlbumsPending) followArtistAlbums(artistId, nonce, 1);
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showArtistDetail(artistId, { updateHash: false }));
      }
    }

    const ARTIST_ALBUM_TRIES = 8;
    const ARTIST_ALBUM_GAP_MS = 1500;

    function artistAlbumCount(albums) {
      return `${albums.length} ${albums.length === 1 ? 'album' : 'albums'}`;
    }

    function followArtistAlbums(artistId, nonce, tries) {
      setTimeout(async () => {
        if (nonce !== ui.viewNonce) return;
        let artist = null;
        try {
          artist = await client.getArtist(artistId);
        } catch {
          return;
        }
        if (nonce !== ui.viewNonce || !artist) return;
        showMoreArtistAlbums(artist);
        if (artist.octoAlbumsPending && tries < ARTIST_ALBUM_TRIES) {
          followArtistAlbums(artistId, nonce, tries + 1);
        }
      }, ARTIST_ALBUM_GAP_MS * Math.min(tries, 3));
    }

    function showMoreArtistAlbums(artist) {
      const ids = list => (list || []).map(album => album.id).join('|');
      const albums = artist.album || [];
      const grid = $('artist-album-grid');
      if (!grid || ids(albums) === ids(ui.detailArtist?.album)) return;
      ui.detailArtist = artist;
      grid.innerHTML = albums.map(albumCardHtml).join('');
      $('artist-album-count').textContent = artistAlbumCount(albums);
    }

    async function showPlaylists({ updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      const reqOpts = signal ? { signal } : {};
      ui.view = 'playlists';
      if (updateHash) pushHash('#/playlists');
      setNavActive('playlists');

      const cache = typeof viewCache !== 'undefined' ? viewCache : null;
      const ttl = typeof CACHE_TTL !== 'undefined' ? CACHE_TTL.playlists : 60000;
      const playlistsSig = list => (list || []).map(p => `${p.id}:${p.name || ''}:${p.songCount || 0}:${p.duration || 0}`).join(',');

      const renderPlaylistsStage = (list, animate) => {
        if (typeof renderSidebarPlaylists === 'function') renderSidebarPlaylists(list);
        else ui.playlists = list;
        $('main-stage').innerHTML = `
          <header class="page-head">
            <h1>Library</h1>
            ${libraryTabs('playlists')}
            <div class="page-controls">
              <button type="button" class="btn btn-primary" id="btn-create-playlist"><svg class="ic"><use href="#pi-plus"/></svg>New playlist</button>
              ${typeof manage !== 'undefined' && manage && capabilities?.current().octoMode ? '<a class="btn" href="#/smart/new"><svg class="ic"><use href="#pi-sliders"/></svg>New smart playlist</a>' : ''}
              <span class="spacer"></span>
              ${list.length ? `<span class="page-count">${list.length} ${list.length === 1 ? 'playlist' : 'playlists'}</span>` : ''}
            </div>
          </header>
          ${list.length
            ? `<div class="album-grid">${list.map(pl => {
                const n = Number(pl.songCount || 0);
                const sub = [`${n} ${n === 1 ? 'song' : 'songs'}`, Number(pl.duration) > 0 ? fmtTotalDuration(pl.duration) : ''].filter(Boolean).join(' · ');
                return `
                <article class="album-card" data-open-playlist="${esc(pl.id)}" tabindex="0" role="button">
                  <div class="album-art-box">${artImgTag(pl.coverArt, 320, PLAYLIST_ART_FALLBACK)}</div>
                  <div class="album-card-title">${esc(pl.name)}</div>
                  <div class="album-card-sub">${esc(sub)}</div>
                </article>`;
              }).join('')}</div>`
            : stateCard('No playlists yet', 'Make one here, or save your queue as a playlist from the queue panel. Every Subsonic app you use sees them too.', { icon: 'pi-playlist' })}`;
        if (animate && typeof animateStage === 'function') animateStage();
      };

      const cached = cache?.playlists || null;
      if (cached) {
        renderPlaylistsStage(cached.items || [], true);
        if (Date.now() - cached.ts > ttl) {
          const prevSig = playlistsSig(cached.items);
          client.getPlaylists(reqOpts).then(fresh => {
            if (cache && (typeof client.isSignedIn !== 'function' || client.isSignedIn())) {
              cache.playlists = { items: fresh, ts: Date.now() };
            }
            if (typeof renderSidebarPlaylists === 'function') renderSidebarPlaylists(fresh);
            else ui.playlists = fresh;
            if (nonce !== ui.viewNonce) return;
            if (playlistsSig(fresh) !== prevSig) renderPlaylistsStage(fresh, false);
          }).catch(() => {});
        }
        return;
      }

      setLoading('Loading playlists…');
      try {
        const list = await client.getPlaylists(reqOpts);
        if (cache && (typeof client.isSignedIn !== 'function' || client.isSignedIn())) {
          cache.playlists = { items: list, ts: Date.now() };
        }
        if (nonce !== ui.viewNonce) return;
        renderPlaylistsStage(list, true);
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showPlaylists({ updateHash: false }));
      }
    }

    async function showPlaylistDetail(playlistId, { updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      const reqOpts = signal ? { signal } : {};
      ui.view = 'playlist';
      ui.activePlaylistId = String(playlistId);
      if (updateHash) pushHash(`#/playlist/${encodeURIComponent(playlistId)}`);
      setLoading('Loading playlist…', 'detail');
      try {
        const pl = await client.getPlaylist(playlistId, reqOpts);
        if (nonce !== ui.viewNonce) return;
        if (!pl) { setError('Playlist not found.'); return; }
        const songs = pl.entry || [];
        ui.detailSongs = songs;
        const rows = songs.map((s, idx) => trackRowHtml(s, idx, { showThumb: true, showNumber: true, useListIndex: true })).join('');
        applyPageLight(doc, pl.coverArt ? client.coverArtUrl(pl.coverArt, 160) : '');
        const plHeroBg = '<div class="detail-hero-bg" aria-hidden="true"></div>';
        $('main-stage').innerHTML = `
          <button type="button" class="back-btn" data-go-back="playlists"><svg class="ic"><use href="#pi-back"/></svg>Back</button>
          <section class="detail-hero">
            ${plHeroBg}
            <div class="detail-art">${artImgTag(pl.coverArt, 400, PLAYLIST_ART_FALLBACK)}</div>
            <div class="detail-info">
              <div class="detail-eyebrow">Playlist${pl.owner ? ` · ${esc(pl.owner)}` : ''}</div>
              <h1>${esc(pl.name)}</h1>
              ${pl.comment ? `<p class="detail-note">${esc(pl.comment)}</p>` : ''}
              <div class="detail-meta">
                <span class="meta-chip">${songs.length} ${songs.length === 1 ? 'song' : 'songs'}</span>
                ${Number(pl.duration) > 0 ? `<span class="meta-chip">${esc(fmtTotalDuration(pl.duration))}</span>` : ''}
              </div>
              <div class="detail-actions">
                ${songs.length ? `<button type="button" class="btn btn-primary" data-play-detail="0"><svg class="ic"><use href="#pi-play"/></svg>Play</button>
                <button type="button" class="btn" data-shuffle-detail="1"><svg class="ic"><use href="#pi-shuffle"/></svg>Shuffle</button>` : ''}
                ${pageMoreHtml()}
                ${songs.length && ui.userProfile?.shareRole !== false ? `<button type="button" class="btn btn-icon-sm in-more" data-share-detail="${esc(pl.name)}" aria-label="Share" title="Share"><svg class="ic"><use href="#pi-share"/></svg><span class="btn-label">Share</span></button>` : ''}
                <button type="button" class="btn btn-danger in-more" data-delete-playlist="${esc(pl.id)}" data-delete-playlist-name="${esc(pl.name)}">Delete</button>
              </div>
            </div>
          </section>
          <section class="track-table">${rows || stateCard('This playlist is empty', 'Use the plus button on any song to add it here.', { icon: 'pi-plus' })}</section>`;
        setNavActive('playlist');
        doc.querySelectorAll('.sidebar-pl-btn').forEach(b => {
          const on = b.dataset.openPlaylist === String(playlistId);
          b.classList.toggle('active', on);
          if (on) b.setAttribute('aria-current', 'page');
          else b.removeAttribute('aria-current');
        });
        syncNavThumb();
        if (typeof animateStage === 'function') animateStage();
        if (manage && capabilities) {
          const mine = manage;
          capabilities.ready().then(() => {
            if (manage !== mine || nonce !== ui.viewNonce) return;
            mine.decoratePlaylistDetail(playlistId, $('main-stage'), () => nonce === ui.viewNonce, pl);
          });
        }
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showPlaylistDetail(playlistId, { updateHash: false }));
      }
    }

    async function showFavorites(tab = ui.favTab, { updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      const reqOpts = signal ? { signal } : {};
      ui.view = 'favorites';
      ui.favTab = tab || 'songs';
      if (updateHash) pushHash(`#/favorites?tab=${encodeURIComponent(ui.favTab)}`);
      setNavActive('favorites');

      const cache = typeof viewCache !== 'undefined' ? viewCache : null;
      const ttl = typeof CACHE_TTL !== 'undefined' ? CACHE_TTL.favorites : 60000;
      const favSig = d => [
        (d?.songs || []).map(s => s.id).join(','),
        (d?.albums || []).map(a => a.id).join(','),
        (d?.artists || []).map(a => a.id).join(','),
      ].join('|');

      const renderFavoritesStage = (fav, animate) => {
        const songs = fav?.songs || [];
        const albums = fav?.albums || [];
        const artists = fav?.artists || [];
        ui.detailSongs = songs;
        const pills = [
          { key: 'songs', label: 'Songs', n: songs.length },
          { key: 'albums', label: 'Albums', n: albums.length },
          { key: 'artists', label: 'Artists', n: artists.length },
        ].map(t => `<button type="button" class="pill${t.key === ui.favTab ? ' active' : ''}" data-fav-tab="${t.key}" aria-pressed="${t.key === ui.favTab}">${esc(t.label)} <span class="pill-count">${esc(t.n)}</span></button>`).join('');

        let content = '';
        if (ui.favTab === 'songs') {
          content = songs.length
            ? `<section class="track-table is-favorites">${songs.map((s, i) => trackRowHtml(s, i, { showThumb: true, showNumber: true, useListIndex: true })).join('')}</section>`
            : stateCard('No favorite songs yet', "Tap the heart while a song plays, or pick Favorite in any song's menu, and it lands here.", { icon: 'pi-heart' });
        } else if (ui.favTab === 'albums') {
          content = albums.length
            ? `<div class="album-grid">${albums.map(albumCardHtml).join('')}</div>`
            : stateCard('No favorite albums yet', 'Albums you heart in any Subsonic app show up here.', { icon: 'pi-disc' });
        } else {
          content = artists.length
            ? `<div class="artist-grid">${artists.map(a => artistCardHtml(a, { showAlbumCount: false })).join('')}</div>`
            : stateCard('No favorite artists yet', 'Artists you heart in any Subsonic app show up here.', { icon: 'pi-users' });
        }

        $('main-stage').innerHTML = `
          <header class="page-head">
            <h1>Favorites</h1>
            <div class="page-controls">
              <div class="pill-bar" role="group" aria-label="Show favorite">${pills}</div>
              <span class="spacer"></span>
              ${ui.favTab === 'songs' && songs.length ? '<button type="button" class="btn btn-primary" data-play-detail="0"><svg class="ic"><use href="#pi-play"/></svg>Play all</button>' : ''}
            </div>
          </header>
          ${content}`;
        if (animate && typeof animateStage === 'function') animateStage();
      };

      const cached = cache?.favorites || null;
      if (cached) {
        renderFavoritesStage(cached.data, true);
        if (Date.now() - cached.ts > ttl) {
          const prevSig = favSig(cached.data);
          client.getStarred2(reqOpts).then(fresh => {
            if (cache && (typeof client.isSignedIn !== 'function' || client.isSignedIn())) {
              cache.favorites = { data: fresh, ts: Date.now() };
            }
            if (nonce !== ui.viewNonce) return;
            if (favSig(fresh) !== prevSig) renderFavoritesStage(fresh, false);
          }).catch(() => {});
        }
        return;
      }

      setLoading('Loading favorites…');
      try {
        const fav = await client.getStarred2(reqOpts);
        if (cache && (typeof client.isSignedIn !== 'function' || client.isSignedIn())) {
          cache.favorites = { data: fav, ts: Date.now() };
        }
        if (nonce !== ui.viewNonce) return;
        renderFavoritesStage(fav, true);
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showFavorites(ui.favTab, { updateHash: false }));
      }
    }

    async function showGenres({ updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      const reqOpts = signal ? { signal } : {};
      ui.view = 'genres';
      if (updateHash) pushHash('#/genres');
      setNavActive('genres');
      setLoading('Loading genres…');
      try {
        const genres = await client.getGenres(reqOpts);
        if (nonce !== ui.viewNonce) return;
        const sortedGenres = (genres || []).slice().sort((a, b) => (Number(b.songCount) || 0) - (Number(a.songCount) || 0));
        $('main-stage').innerHTML = `
          <header class="page-head">
            <h1>Genres</h1>
            ${libraryTabs('genres')}
            ${sortedGenres.length ? `<div class="page-controls">
              <input type="search" id="genres-filter-input" class="inline-filter" placeholder="Filter genres…" aria-label="Filter genres" autocomplete="off" />
              <span class="spacer"></span>
              <span class="page-count" id="genres-count">${sortedGenres.length.toLocaleString('en-US')} ${sortedGenres.length === 1 ? 'genre' : 'genres'}</span>
            </div>` : ''}
          </header>
          <section class="shelf" id="genres-grid-host"></section>`;
        const renderGenres = term => {
          const q = String(term || '').trim().toLowerCase();
          const filtered = q ? sortedGenres.filter(g => String(g.value || '').toLowerCase().includes(q)) : sortedGenres;
          const countEl = $('genres-count');
          if (countEl) {
            countEl.textContent = q
              ? `${filtered.length.toLocaleString('en-US')} of ${sortedGenres.length.toLocaleString('en-US')} genres`
              : `${sortedGenres.length.toLocaleString('en-US')} ${sortedGenres.length === 1 ? 'genre' : 'genres'}`;
          }
          const host = $('genres-grid-host');
          if (!host) return;
          if (!sortedGenres.length) {
            host.innerHTML = stateCard('No genres yet', 'Genres come from your files\' tags and appear after a library scan.', { icon: 'pi-tag' });
          } else if (!filtered.length) {
            host.innerHTML = stateCard('No matching genres', 'Try a different filter term.', { icon: 'pi-search' });
          } else {
            host.innerHTML = `<div class="genre-cloud">${filtered.map(g => {
              const n = Number(g.songCount || 0);
              return `
              <button type="button" class="genre-chip" data-open-genre="${esc(g.value)}">
                <span>${esc(g.value)}</span>
                <span class="genre-count">${esc(n)} ${n === 1 ? 'song' : 'songs'}</span>
              </button>`;
            }).join('')}</div>`;
          }
        };
        renderGenres('');
        $('genres-filter-input')?.addEventListener('input', ev => {
          if (nonce !== ui.viewNonce) return;
          renderGenres(ev.target.value);
        });
        if (typeof animateStage === 'function') animateStage();
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showGenres({ updateHash: false }));
      }
    }

    async function showRecent({ updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      const reqOpts = signal ? { signal } : {};
      ui.view = 'recent';
      if (updateHash) pushHash('#/recent');
      setNavActive('recent');
      setLoading('Loading recently added…');
      try {
        const cachedSongs = typeof viewCache !== 'undefined' && viewCache?.songs?.songs ? viewCache.songs.songs : null;
        const [newestAlbums, songPool] = await Promise.all([
          client.getAlbumList2('newest', 18, 0, reqOpts).catch(err => { if (err?.aborted) throw err; return []; }),
          cachedSongs
            ? Promise.resolve(cachedSongs)
            : client.search3('', { songCount: 150, songOffset: 0, albumCount: 0, artistCount: 0, ...reqOpts })
                .then(res => res?.songs || [])
                .catch(err => { if (err?.aborted) throw err; return []; }),
        ]);
        if (nonce !== ui.viewNonce) return;
        const recentSongs = sortClassicSongs(songPool || [], 'created', 'desc').slice(0, 50);
        ui.detailSongs = recentSongs;
        $('main-stage').innerHTML = `
          <header class="page-head">
            <div class="songs-page-top">
              <div class="songs-page-heading">
                <h1>Recently added</h1>
                <p class="page-count songs-page-sub">${newestAlbums.length ? `${newestAlbums.length} recent ${newestAlbums.length === 1 ? 'album' : 'albums'}` : 'Latest additions to your library'}</p>
              </div>
              <div class="songs-page-actions">
                ${recentSongs.length ? `<button type="button" class="btn btn-primary" data-play-detail="0"><svg class="ic"><use href="#pi-play"/></svg>Play</button>
                <button type="button" class="btn" data-shuffle-detail="1"><svg class="ic"><use href="#pi-shuffle"/></svg>Shuffle</button>` : ''}
                <button type="button" class="btn btn-ghost" data-lib-view="songs">All songs</button>
              </div>
            </div>
          </header>
          <section class="shelf">
            <div class="shelf-head">
              <div class="shelf-head-left"><h2>Latest albums</h2></div>
              ${newestAlbums.length ? '<button type="button" class="shelf-link" data-open-albums-sort="newest">All albums<svg class="ic" aria-hidden="true"><use href="#pi-chev-right"/></svg></button>' : ''}
            </div>
            ${newestAlbums.length
              ? `<div class="album-grid">${newestAlbums.map(albumCardHtml).join('')}</div>`
              : stateCard('No albums yet', 'Newly scanned albums appear here.', { icon: 'pi-disc' })}
          </section>
          ${recentSongs.length ? `<section class="shelf">
            <div class="shelf-head">
              <div class="shelf-head-left"><h2>Latest songs</h2></div>
              <button type="button" class="shelf-link" data-lib-view="songs">Open Songs<svg class="ic" aria-hidden="true"><use href="#pi-chev-right"/></svg></button>
            </div>
            <div class="track-table">${recentSongs.map((s, i) => trackRowHtml(s, i, { showThumb: true, showNumber: true, useListIndex: true })).join('')}</div>
          </section>` : ''}`;
        if (typeof animateStage === 'function') animateStage();
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showRecent({ updateHash: false }));
      }
    }

    async function showExplore({ updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      const reqOpts = signal ? { signal } : {};
      ui.view = 'explore';
      if (updateHash) pushHash('#/explore');
      setNavActive('explore');
      setLoading('Loading live radio and genres…');
      try {
        const [genres, stations] = await Promise.all([
          client.getGenres(reqOpts).catch(err => { if (err?.aborted) throw err; return []; }),
          client.getInternetRadioStations(reqOpts).catch(err => { if (err?.aborted) throw err; return []; }),
        ]);
        if (nonce !== ui.viewNonce) return;
        const live = liveRadioNow(engine.getSnapshot());
        ui.radioStations.clear();
        stations.forEach((st, idx) => {
          const key = String(st.id || `radio-${idx}`);
          ui.radioStations.set(key, st);
        });
        const sortedGenres = genres.slice().sort((a, b) => (Number(b.songCount) || 0) - (Number(a.songCount) || 0));
        $('main-stage').innerHTML = `
          <header class="page-head">
            <h1>Live radio</h1>
          </header>
          <section class="shelf">
            <div class="shelf-head"><h2>Internet radio</h2>${ui.userProfile?.adminRole === true ? '<a class="shelf-link" href="#/radio-stations"><svg class="ic" aria-hidden="true"><use href="#pi-pencil"/></svg>Edit stations</a>' : ''}</div>
            ${stations.length
              ? `<div class="radio-grid">${stations.map((st, idx) => radioCardHtml(String(st.id || `radio-${idx}`), st, live)).join('')}</div>`
              : (ui.userProfile?.adminRole === true
                ? stateCard('No radio stations yet', 'Add a station and everyone on this server can tune in here.', { icon: 'pi-radio', action: '<a class="btn btn-primary" href="#/radio-stations">Add a station</a>' })
                : stateCard('No radio stations yet', 'The person who runs this server can add stations for everyone.', { icon: 'pi-radio' }))}
          </section>
          <section class="shelf">
            <div class="shelf-head"><h2>Genres</h2></div>
            ${sortedGenres.length
              ? `<div class="genre-cloud">${sortedGenres.map(g => {
                  const n = Number(g.songCount || 0);
                  return `
                  <button type="button" class="genre-chip" data-open-genre="${esc(g.value)}">
                    <span>${esc(g.value)}</span>
                    <span class="genre-count">${esc(n)} ${n === 1 ? 'song' : 'songs'}</span>
                  </button>`;
                }).join('')}</div>`
              : stateCard('No genres yet', 'Genres come from your files\' tags and appear after a library scan.', { icon: 'pi-disc' })}
          </section>`;
        if (typeof animateStage === 'function') animateStage();
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showExplore({ updateHash: false }));
      }
    }

    async function showGenreDetail(genre, { updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      const reqOpts = signal ? { signal } : {};
      ui.view = 'genre';
      if (updateHash) pushHash(`#/genre/${encodeURIComponent(genre)}`);
      setLoading(`Loading ${genre}…`);
      try {
        const songs = await client.getSongsByGenre(genre, 100, 0, reqOpts);
        if (nonce !== ui.viewNonce) return;
        ui.detailSongs = songs;
        $('main-stage').innerHTML = `
          <button type="button" class="back-btn" data-go-back="explore"><svg class="ic"><use href="#pi-back"/></svg>Back</button>
          <header class="page-head">
            <h1>${esc(genre)}</h1>
            <div class="page-controls">
              ${songs.length ? `<button type="button" class="btn btn-primary" data-play-detail="0"><svg class="ic"><use href="#pi-play"/></svg>Play</button>
              <button type="button" class="btn" data-shuffle-detail="1"><svg class="ic"><use href="#pi-shuffle"/></svg>Shuffle</button>` : ''}
              <span class="spacer"></span>
              <span class="page-count">${songs.length}${songs.length >= 100 ? '+' : ''} ${songs.length === 1 ? 'song' : 'songs'}</span>
            </div>
          </header>
          <section class="track-table">${songs.map((s, i) => trackRowHtml(s, i, { showThumb: true, showNumber: true, useListIndex: true })).join('') || stateCard('No songs in this genre', 'Its songs may have been retagged since the last scan.', { icon: 'pi-disc' })}</section>`;
        if (typeof animateStage === 'function') animateStage();
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showGenreDetail(genre, { updateHash: false }));
      }
    }

    async function showSearch(query, { updateHash = true } = {}) {
      const nonce = ++ui.viewNonce;
      const signal = typeof beginViewLoad === 'function' ? beginViewLoad() : null;
      const reqOpts = signal ? { signal } : {};
      ui.view = 'search';
      ui.searchQuery = query;
      if (updateHash) pushHash(`#/search?q=${encodeURIComponent(query)}`);
      setNavActive('search');
      setLoading(`Searching for "${query}"…`);
      try {
        const res = await client.search3(query, reqOpts);
        if (nonce !== ui.viewNonce) return;
        ui.detailSongs = res.songs;
        const empty = !res.artists.length && !res.albums.length && !res.songs.length;
        $('main-stage').innerHTML = `
          <header class="page-head">
            <h1>Search</h1>
            <div class="page-controls"><span class="page-count">Results for “${esc(query)}”</span></div>
          </header>
          ${empty ? stateCard(`Nothing matches “${query}”`, 'Check the spelling, or try part of an artist, album or song name.', { icon: 'pi-search' }) : ''}
          ${res.songs.length ? `<section class="shelf"><div class="shelf-head"><h2>Songs</h2></div><section class="track-table">${res.songs.map((s, i) => trackRowHtml(s, i, { showThumb: true, showNumber: false })).join('')}</section></section>` : ''}
          ${res.albums.length ? `<section class="shelf"><div class="shelf-head"><h2>Albums</h2></div><div class="album-grid">${res.albums.map(albumCardHtml).join('')}</div></section>` : ''}
          ${res.artists.length ? `<section class="shelf"><div class="shelf-head"><h2>Artists</h2></div><div class="artist-grid">${res.artists.map(a => artistCardHtml(a, { showAlbumCount: false })).join('')}</div></section>` : ''}`;
        if (typeof animateStage === 'function') animateStage();
      } catch (err) {
        if (err?.aborted || nonce !== ui.viewNonce) return;
        setError(err, () => showSearch(query, { updateHash: false }));
      }
    }

    // ── Modals: Create Playlist, Add to Playlist, Delete Confirm, Share, Quality, Mobile More ─
    function openCreatePlaylistModal(initialSongIds = []) {
      openModal('New playlist', `
        <form id="modal-pl-form" style="display:flex;flex-direction:column;gap:14px">
          <label class="field">
            <span>Playlist name</span>
            <input type="text" id="modal-pl-name" placeholder="e.g. Weekend Drive" required />
          </label>
          <div style="display:flex;justify-content:flex-end;gap:8px">
            <button type="button" class="btn btn-ghost" data-close-modal="1">Cancel</button>
            <button type="submit" class="btn btn-primary">Create</button>
          </div>
        </form>`, body => {
        const input = body.querySelector('#modal-pl-name');
        input?.focus();
        body.querySelector('#modal-pl-form')?.addEventListener('submit', async ev => {
          ev.preventDefault();
          const name = (input?.value || '').trim();
          if (!name) return;
          try {
            await client.createPlaylist(name, initialSongIds);
            viewCache.playlists = null;
            closeModal();
            toast(`Created "${name}".`);
            await refreshSidebarPlaylists();
            if (ui.view === 'playlists') showPlaylists({ updateHash: false });
          } catch (err) {
            toast(err.message, 'error');
          }
        });
      });
    }

    function openDeletePlaylistModal(playlistId, playlistName) {
      openModal('Delete playlist?', `
        <p style="margin:0;color:var(--ink-1);line-height:1.5">
          Remove <strong>${esc(playlistName || 'this playlist')}</strong>? Your music files on disk will not be affected.
        </p>
        <div style="display:flex;justify-content:flex-end;gap:8px;margin-top:6px">
          <button type="button" class="btn btn-ghost" data-close-modal="1">Cancel</button>
          <button type="button" class="btn btn-danger" id="confirm-del-pl">Delete playlist</button>
        </div>`, body => {
        body.querySelector('#confirm-del-pl')?.addEventListener('click', async () => {
          try {
            await client.deletePlaylist(playlistId);
            viewCache.playlists = null;
            closeModal();
            toast('Playlist deleted.');
            await refreshSidebarPlaylists();
            navigateRoute({ name: 'playlists' });
          } catch (err) {
            toast(err.message, 'error');
          }
        });
      });
    }

    function openAddToPlaylistModal(songId) {
      const resolveId = id => (typeof acq !== 'undefined' && acq?.landed?.get(String(id || ''))) || id;
      const targetIds = Array.isArray(songId)
        ? songId.map(resolveId)
        : resolveId(songId);
      const initialIds = Array.isArray(targetIds) ? targetIds : [targetIds];
      const opts = ui.playlists.filter(pl => pl.octoSmart !== true).map(pl => `
        <button type="button" class="modal-option" data-pick-pl="${esc(pl.id)}">
          <span>${esc(pl.name)}</span>
          <span style="font-size:12px;color:var(--ink-2)">${esc(pl.songCount || 0)} tracks</span>
        </button>`).join('');
      openModal('Add to playlist', `
        <div class="modal-list">
          ${opts || '<p style="margin:0;color:var(--ink-2)">No playlists yet. Create one below.</p>'}
        </div>
        <button type="button" class="btn btn-primary" id="modal-new-pl-with-song">+ Create new playlist</button>`, body => {
        body.onclick = async ev => {
          const btn = ev.target.closest('[data-pick-pl]');
          if (btn) {
            try {
              await client.updatePlaylist(btn.dataset.pickPl, { songIdToAdd: targetIds });
              viewCache.playlists = null;
              closeModal();
              toast('Added to playlist.');
              refreshSidebarPlaylists();
            } catch (err) {
              toast(err.message, 'error');
            }
          }
          if (ev.target.closest('#modal-new-pl-with-song')) {
            openCreatePlaylistModal(initialIds);
          }
        };
      });
    }

    async function openShareModal(songIds, defaultDesc) {
      if (!songIds.length) return;
      if (ui.userProfile?.shareRole === false) {
        toast('Your account does not have permission to create shares.', 'error');
        return;
      }
      const canDownload = ui.userProfile?.downloadRole !== false;
      openModal('Share music', `
        <form id="modal-share-form" style="display:flex;flex-direction:column;gap:14px">
          <p style="margin:0;color:var(--ink-2)">Create a public listening link for ${songIds.length} ${songIds.length === 1 ? 'track' : 'tracks'} with no account required.</p>
          <label class="field">
            <span>Description</span>
            <input type="text" id="share-desc-input" value="${esc(defaultDesc || '')}" placeholder="e.g. Weekend album recommendation" />
          </label>
          <div class="settings-card">
            <div class="settings-row">
              <div class="settings-label-wrap">
                <div class="settings-label">Link expires</div>
                <div class="settings-note">Automatically stop working after this window</div>
              </div>
              <select class="settings-select" id="share-expiry-select">
                <option value="24h">24 hours</option>
                <option value="7d" selected>7 days</option>
                <option value="30d">30 days</option>
                <option value="never">Never</option>
              </select>
            </div>
            <div class="settings-row">
              <div class="settings-label-wrap">
                <div class="settings-label">Allow downloads</div>
                <div class="settings-note">${canDownload ? 'Let recipients download original audio files' : 'Download role is disabled on your account'}</div>
              </div>
              <label class="switch">
                <input type="checkbox" id="share-download-toggle" ${canDownload ? '' : 'disabled'} />
                <span class="switch-track"></span>
              </label>
            </div>
          </div>
          <div style="display:flex;justify-content:flex-end;gap:8px">
            <button type="button" class="btn btn-ghost" data-close-modal="1">Cancel</button>
            <button type="submit" class="btn btn-primary" id="share-create-btn">Create share link</button>
          </div>
        </form>`, body => {
        body.querySelector('#share-desc-input')?.focus();
        body.querySelector('#modal-share-form')?.addEventListener('submit', async ev => {
          ev.preventDefault();
          const btn = body.querySelector('#share-create-btn');
          if (btn) { btn.disabled = true; btn.textContent = 'Creating…'; }
          const desc = (body.querySelector('#share-desc-input')?.value || '').trim() || defaultDesc || '';
          const expKey = body.querySelector('#share-expiry-select')?.value || '7d';
          const downloadable = Boolean(canDownload && body.querySelector('#share-download-toggle')?.checked);
          const nowMs = Date.now();
          let expiresMs = null;
          if (expKey === '24h') expiresMs = nowMs + (24 * 3600 * 1000);
          else if (expKey === '7d') expiresMs = nowMs + (7 * 24 * 3600 * 1000);
          else if (expKey === '30d') expiresMs = nowMs + (30 * 24 * 3600 * 1000);
          try {
            const share = await client.createShare(songIds, desc, expiresMs, downloadable);
            const sharePath = share?.url || (share?.id ? `/share/${share.id}` : '');
            const fullUrl = sharePath.startsWith('http') ? sharePath : `${window.location.origin}${sharePath}`;
            openModal('Share link ready', `
              <p style="margin:0;color:var(--ink-1)">Anyone with this link can listen in their browser with no account required.</p>
              <div class="share-url-box">
                <input type="text" id="share-url-input" readonly value="${esc(fullUrl)}" />
                <button type="button" class="btn btn-primary btn-sm" id="share-copy-btn">Copy</button>
              </div>`, readyBody => {
              readyBody.querySelector('#share-copy-btn')?.addEventListener('click', async () => {
                if (await root.OctoPlayerPages.copyText(fullUrl)) {
                  toast('Link copied.', 'info', { showArt: false });
                  return;
                }
                const box = readyBody.querySelector('#share-url-input');
                box?.focus();
                box?.select();
                toast("Your browser didn't let Octo copy it. The link is selected, so copy it from there.", 'info', { showArt: false });
              });
            });
          } catch (err) {
            openModal('Could not create share', `<p style="margin:0;color:var(--bad-ink)">${esc(err.message)}</p>`);
          }
        });
      });
    }

    function openSignalPathModal() {
      const restoreFocusSel = typeof ui !== 'undefined' && ui ? (ui.spFocusSel || '') : '';
      if (typeof ui !== 'undefined' && ui) ui.spFocusSel = '';
      const snap = engine.getSnapshot();
      const spTrack = snap.track || null;
      const spTrackId = String(spTrack?.id || '');
      const spLanded = Boolean(spTrack && (acq.landed.has(spTrackId) || acq.phases.get(spTrackId)?.phase === 'done'));
      let sp = null;
      if (spTrack && root.OctoPlayerDsp?.buildSignalPath) {
        sp = root.OctoPlayerDsp.buildSignalPath({
          track: spTrack,
          streamSpec: snap.streamSpec,
          quality: snap.quality || client.getQuality(),
          dspActive: Boolean(snap.dspActive),
          replayGain: snap.replayGain || null,
          userPrefs: prefs?.getUser?.() || {},
          outputSampleRate: snap.outputSampleRate || 0,
          outputLabel: snap.outputLabel || 'System Default',
          albumGaplessBypassed: Boolean(snap.albumGaplessBypassed),
          landed: spLanded,
        });
      } else {
        sp = (typeof engine.getSignalPath === 'function' ? engine.getSignalPath({ landed: spLanded }) : null) || snap.signalPath;
      }
      const u = prefs?.getUser?.() || {};
      const currentQ = client.getQuality().key;
      const capKbps = Number(ui.userProfile?.maxBitRate || 0);

      const statusHtml = sp && sp.status !== 'idle'
        ? `
          <div class="signal-path-head">
            <div class="signal-path-status">
              <span class="sp-dot is-${esc(sp.status)}"></span>
              <span>${esc(sp.statusLabel)} Signal Path</span>
            </div>
            <span class="meta-chip">${esc(snap.quality?.shortLabel || 'Original')}</span>
          </div>
          <div class="signal-nodes">
            ${sp.nodes.map(n => `
              <div class="signal-node">
                <div class="signal-node-stage">${esc(n.stage)}</div>
                <div class="signal-node-title">${esc(n.title)}</div>
                <div class="signal-node-detail">${esc(n.detail)}</div>
              </div>`).join('')}
          </div>`
        : `<div class="sp-idle-strip">
            <span class="sp-dot is-idle" aria-hidden="true"></span>
            <div class="sp-idle-copy">
              <div class="sp-idle-title">Nothing playing yet</div>
              <div class="sp-idle-sub">Start a track to inspect its live source, transport, DSP, and output pipeline.</div>
            </div>
          </div>`;

      const capHtml = capKbps > 0
        ? `<div class="sp-cap-note"><svg class="ic" aria-hidden="true"><use href="#pi-info"/></svg><span>Your account has a server bitrate cap of <strong>${esc(capKbps)} kbps</strong>.</span></div>`
        : '';

      const qualityMeta = {
        original: { sub: 'Direct stream · untouched studio file', badge: 'RAW', kbps: 0 },
        'opus-192': { sub: 'Transparent audio · efficient bandwidth', badge: 'OPUS', kbps: 192 },
        'mp3-320': { sub: 'High bitrate · widest compatibility', badge: '320k', kbps: 320 },
        'mp3-128': { sub: 'Data saver · lighter mobile playback', badge: '128k', kbps: 128 },
      };
      const presetRows = root.OctoSubsonic.QUALITY_PRESETS.map(q => {
        const active = q.key === currentQ;
        const meta = qualityMeta[q.key] || { sub: q.label || '', badge: q.maxBitRate ? `${q.maxBitRate}k` : 'AUTO', kbps: Number(q.maxBitRate) || 0 };
        const isCapped = capKbps > 0 && (meta.kbps === 0 || meta.kbps > capKbps);
        const subText = isCapped ? `Capped to ${capKbps}k by server` : meta.sub;
        return `
          <button type="button" class="sp-quality-opt${active ? ' is-active' : ''}" role="radio" aria-checked="${active}" tabindex="${active ? '0' : '-1'}" data-sp-quality="${esc(q.key)}">
            <span class="sp-quality-copy">
              <span class="sp-quality-name">${esc(q.shortLabel)}</span>
              <span class="sp-quality-sub">${esc(subText)}</span>
            </span>
            <span class="sp-quality-right">
              <span class="sp-quality-badge">${esc(meta.badge)}</span>
              <span class="sp-quality-check" aria-hidden="true"><svg class="ic"><use href="#pi-check"/></svg></span>
            </span>
          </button>`;
      }).join('');

      const spShowAdd = Boolean(spTrack && (isExternalLive(spTrack) || (isExternalItem(spTrack) && spLanded)));
      let spAddHtml = '';
      if (spShowAdd) {
        const spEntry = acq.phases.get(spTrackId)
          || (acq.landed.has(spTrackId) ? { phase: 'done', progress: 100, error: '', libraryId: acq.landed.get(spTrackId) } : null);
        const spPhase = spEntry?.phase || 'none';
        const spLabel = phaseLabel(spEntry);
        const spCls = spPhase !== 'none'
          ? ` is-${spPhase}${isInFlightPhase(spPhase) ? ' is-busy' : ''}`
          : '';
        const spSig = `sp:${spPhase}:${spEntry?.progress ?? ''}:${spEntry?.error ?? ''}`;
        spAddHtml = `<button type="button" class="btn btn-sm signal-actions-cta signal-add-btn${spCls}" id="sp-add-library" data-add-library-song="${esc(spTrackId)}" data-song-title="${esc(spTrack.title || '')}" data-render-sig="${esc(spSig)}" aria-label="${esc(spLabel)}" title="${esc(spLabel)}">${renderDetailAddAlbumContent(spEntry)}</button>`;
      }

      const rgOn = Boolean(u.replayGainMode && u.replayGainMode !== 'off');
      if (rgOn && typeof ui !== 'undefined' && ui) ui.lastReplayGainMode = u.replayGainMode;
      const rgVal = rgOn ? u.replayGainMode.toUpperCase() : 'Off';
      const eqOn = Boolean(u.eqEnabled);
      const eqVal = eqOn ? (u.eqPreset || 'On') : 'Off';
      const qualityHint = spTrack
        ? 'Changes apply right away and briefly reload the current track.'
        : 'Applies to playback on this device.';

      openModal('Audio Signal Path', `
        ${statusHtml}
        ${capHtml}
        <div class="settings-group sp-section">
          <div class="settings-group-title">Streaming Quality</div>
          <p class="sp-group-hint">${esc(qualityHint)}</p>
          <div class="sp-quality-list" role="radiogroup" aria-label="Streaming quality">${presetRows}</div>
        </div>
        <div class="settings-group sp-section">
          <div class="settings-group-title">Quick Sound Controls</div>
          <p class="sp-group-hint">Applied live without interrupting playback.</p>
          <div class="signal-actions">
            ${spAddHtml}
            <div class="signal-actions-row">
              <button type="button" class="sp-toggle-tile${rgOn ? ' is-on' : ''}" id="sp-toggle-rg" aria-pressed="${rgOn}">
                <span class="sp-tile-copy">
                  <span class="sp-tile-label">ReplayGain</span>
                  <span class="sp-tile-state">${esc(rgVal)}</span>
                </span>
                <span class="sp-tile-switch" aria-hidden="true"></span>
              </button>
              <button type="button" class="sp-toggle-tile${eqOn ? ' is-on' : ''}" id="sp-toggle-eq" aria-pressed="${eqOn}">
                <span class="sp-tile-copy">
                  <span class="sp-tile-label">10-Band EQ</span>
                  <span class="sp-tile-state">${esc(eqVal)}</span>
                </span>
                <span class="sp-tile-switch" aria-hidden="true"></span>
              </button>
            </div>
            <button type="button" class="btn btn-ghost btn-sm signal-actions-cta" id="sp-open-settings">All Audio Settings</button>
          </div>
        </div>`, body => {
        if (restoreFocusSel) body.querySelector?.(restoreFocusSel)?.focus?.({ preventScroll: true });
        const selectQuality = qKey => {
          if (!qKey || qKey === currentQ) return;
          engine.setQuality(qKey);
          const nextQ = client.getQuality();
          const msg = capKbps > 0 && (!nextQ.maxBitRate || nextQ.maxBitRate > capKbps)
            ? `Quality set to ${nextQ.shortLabel} (server capped at ${capKbps}k).`
            : `Quality set to ${nextQ.shortLabel}.`;
          toast(msg);
          if (typeof ui !== 'undefined' && ui) ui.spFocusSel = `[data-sp-quality="${qKey}"]`;
          openSignalPathModal();
        };
        body.onkeydown = ev => {
          const isNext = ev.key === 'ArrowDown' || ev.key === 'ArrowRight';
          const isPrev = ev.key === 'ArrowUp' || ev.key === 'ArrowLeft';
          if (!isNext && !isPrev) return;
          const activeOpt = ev.target?.closest?.('[data-sp-quality]');
          if (!activeOpt || typeof body.querySelectorAll !== 'function') return;
          const opts = Array.from(body.querySelectorAll('[data-sp-quality]'));
          const idx = opts.indexOf(activeOpt);
          if (idx < 0 || opts.length < 2) return;
          ev.preventDefault();
          const nextIdx = (idx + (isNext ? 1 : -1) + opts.length) % opts.length;
          const targetOpt = opts[nextIdx];
          targetOpt?.focus?.({ preventScroll: true });
          if (targetOpt?.dataset?.spQuality) selectQuality(targetOpt.dataset.spQuality);
        };
        body.onclick = ev => {
          if (ev.target.closest('#sp-add-library') && spTrack) {
            requestAddSong(spTrack.id, spTrack.title || '');
            return;
          }
          const qBtn = ev.target.closest('[data-sp-quality]');
          if (qBtn) {
            selectQuality(qBtn.dataset.spQuality);
            return;
          }
          if (ev.target.closest('#sp-toggle-rg') && prefs) {
            const cur = prefs.getUser().replayGainMode;
            const preferred = (typeof ui !== 'undefined' && ui && ui.lastReplayGainMode && ui.lastReplayGainMode !== 'off')
              ? ui.lastReplayGainMode
              : 'smart';
            if (cur && cur !== 'off' && typeof ui !== 'undefined' && ui) ui.lastReplayGainMode = cur;
            const nextMode = cur === 'off' || !cur ? preferred : 'off';
            prefs.setUser({ replayGainMode: nextMode });
            const modeLabel = nextMode === 'off' ? 'turned off' : `set to ${nextMode.charAt(0).toUpperCase()}${nextMode.slice(1)}`;
            toast(`ReplayGain ${modeLabel}.`);
            if (typeof ui !== 'undefined' && ui) ui.spFocusSel = '#sp-toggle-rg';
            openSignalPathModal();
            return;
          }
          if (ev.target.closest('#sp-toggle-eq') && prefs) {
            const nextEq = !prefs.getUser().eqEnabled;
            prefs.setUser({ eqEnabled: nextEq });
            toast(`Equalizer ${nextEq ? 'enabled' : 'disabled'}.`);
            if (typeof ui !== 'undefined' && ui) ui.spFocusSel = '#sp-toggle-eq';
            openSignalPathModal();
            return;
          }
          if (ev.target.closest('#sp-open-settings')) {
            openSettingsModal('playback');
          }
        };
      }, { cardClass: 'modal-audio-quality' });
    }

    const KEYBOARD_SHORTCUTS = [
      ['Space / K', 'Play or pause'],
      ['Left / Right', 'Seek backward / forward 10s'],
      ['Shift + Left / Right', 'Previous / next track'],
      ['N / P', 'Next / previous track'],
      ['S', 'Toggle shuffle'],
      ['R', 'Cycle repeat mode'],
      ['M', 'Mute or unmute'],
      ['L', 'Love current track'],
      ['Q', 'Open or close queue'],
      ['F', 'Full-screen Now Playing'],
      ['I', 'Inspect Signal Path'],
      ['/', 'Focus search'],
      ['Ctrl / Cmd + K', 'Quick search and command palette'],
      [',', 'Open Settings'],
      ['?', 'Show keyboard shortcuts'],
      ['Alt + Up / Down', 'Reorder focused queue track'],
      ['Ctrl / Cmd + Z', 'Undo queue change or reset'],
    ];

    function openShortcutsModal() {
      const enabled = prefs?.getDevice?.().singleKeyShortcuts !== false;
      openModal('Keyboard Shortcuts', `
        <p style="margin:0;color:var(--ink-2)">Single-key shortcuts are currently <strong>${enabled ? 'enabled' : 'disabled'}</strong>. You can toggle them in Settings &rarr; Shortcuts &amp; Account.</p>
        <div class="shortcut-grid">
          ${KEYBOARD_SHORTCUTS.map(([k, desc]) => `
            <div class="shortcut-row">
              <span>${esc(desc)}</span>
              <span class="kbd-chip">${esc(k)}</span>
            </div>`).join('')}
        </div>`, null, { wide: true });
    }

    let trackMenuState = null;

    function isTrackMenuOpen() {
      const menu = $('track-menu');
      return Boolean(menu && isOverlayActive(menu));
    }

    function closeTrackMenu({ restoreFocus = false } = {}) {
      const menu = $('track-menu');
      const prev = trackMenuState;
      trackMenuState = null;
      ui.keeper?.release('track-menu');
      if (prev?.triggerEl && typeof prev.triggerEl.setAttribute === 'function') {
        prev.triggerEl.setAttribute('aria-expanded', 'false');
      }
      if (menu && !menu.hidden) {
        closeOverlay(menu, 140, () => {
          if (!trackMenuState && menu.hidden) menu.innerHTML = '';
        });
      }
      if (restoreFocus && prev?.returnFocusTo && typeof prev.returnFocusTo.focus === 'function') {
        try { prev.returnFocusTo.focus({ preventScroll: true }); } catch {}
      }
    }

    function keepMenuPlace(menu, trigger, { moved, lost }) {
      if (!ui.keeper || !trigger) return;
      const stage = $('main-stage');
      if (stage?.contains?.(trigger)) {
        stage._octoStageAnimCleanup?.();
        ui.pages?.stay();
      }
      ui.keeper.hold(menu.id, {
        trigger,
        moved,
        lost,
        shift: by => { menu.style.top = `${Math.round(parseFloat(menu.style.top) + by)}px`; },
      });
    }

    function keepTrackMenu(menu, trigger) {
      keepMenuPlace(menu, trigger, {
        moved: again => {
          trackMenuState.triggerEl = again;
          trackMenuState.returnFocusTo = again;
          again.setAttribute('aria-expanded', 'true');
        },
        lost: () => closeTrackMenu(),
      });
    }

    function queuePlaceOf(song, near) {
      const places = engine.getSnapshot().queue.map((t, i) => (t.id === song.id ? i : -1)).filter(i => i >= 0);
      if (!places.length) return -1;
      return places.reduce((best, i) => (Math.abs(i - near) < Math.abs(best - near) ? i : best));
    }

    function openTrackMenu({ song, trigger = null, isRadio = false, fromImmersive = false, queueIndex = -1 } = {}) {
      const menu = $('track-menu');
      if (!menu || !song) return;

      const W = SONG_FIX_WORDS;
      const returnFocusTo = trigger || doc.activeElement || null;
      const actions = new Map();
      const rows = [];
      const addItem = (id, label, icon, handler) => {
        actions.set(id, handler);
        rows.push(
          `<button type="button" class="menu-item" role="menuitem" data-track-menu-action="${esc(id)}"><svg class="ic" aria-hidden="true"><use href="#${esc(icon)}"/></svg><span>${esc(label)}</span></button>`,
        );
      };

      const canFix = canOfferSongFix(song, {
        supportsSongFix: Boolean(ui.supportsSongFix),
        supportsStreamVersions: Boolean(ui.supportsStreamVersions),
        isRadio: Boolean(isRadio),
      });
      const inQueue = queueIndex >= 0;
      if (!isRadio) {
        if (typeof isExternalLive === 'function' && isExternalLive(song)) {
          addItem('addLibrary', W.menuAddLibrary, 'pi-plus', () => requestAddSong(song.id, song.title || ''));
        } else {
          const loved = Boolean(song.starred);
          addItem(
            'favorite',
            loved ? W.menuUnfavorite : W.menuFavorite,
            loved ? 'pi-heart-fill' : 'pi-heart',
            () => favoriteFromMenu(song, loved),
          );
        }
      }
      if (inQueue) {
        const atPlace = act => from => {
          const at = queuePlaceOf(song, Number(from?.dataset?.qMenu ?? queueIndex));
          if (at >= 0) act(at);
        };
        addItem('queueRemove', W.menuQueueRemove, 'pi-close', atPlace(at => engine.removeAt(at)));
        if (queueIndex > 0) addItem('queueUp', W.menuQueueUp, 'pi-chev-up', atPlace(at => engine.moveTrack(at, at - 1)));
        if (queueIndex < engine.getSnapshot().queue.length - 1) addItem('queueDown', W.menuQueueDown, 'pi-chev-down', atPlace(at => engine.moveTrack(at, at + 1)));
      }
      if (canFix) {
        addItem('fix', W.menuFix, 'pi-wrench', from => openSongFixModal(song, { trigger: from || returnFocusTo }));
      }
      if (!isRadio) {
        addItem('details', W.menuDetails, 'pi-info', from => openSongDetailsModal(song, { trigger: from || returnFocusTo, isRadio }));
      }

      if (!isRadio) {
        if (rows.length > 0) rows.push('<div class="menu-sep" role="separator"></div>');
        if (!fromImmersive && !inQueue) {
          addItem('playNext', W.menuPlayNext, 'pi-queue', () => {
            engine.playNext(song);
            toast(`Playing "${song.title}" next${onDevice()}`, 'info', queueNote({ track: song }));
          });
          addItem('enqueue', W.menuAddQueue, 'pi-plus', () => {
            engine.enqueue([song]);
            toast(`Added "${song.title}" to queue${onDevice()}`, 'info', queueNote({ track: song }));
          });
        }
        addItem('playlist', W.menuAddPlaylist, 'pi-playlist-add', () => openAddToPlaylistModal(song.id));
        if (ui.userProfile?.shareRole !== false) {
          addItem('share', W.menuShare, 'pi-share', () => {
            const label = `${song.title || 'Track'}${song.artist ? ` - ${song.artist}` : ''}`;
            openShareModal([song.id], label);
          });
        }
        if (typeof startQuickRadio === 'function') {
          rows.push('<div class="menu-sep" role="separator"></div>');
          addItem('radio', W.menuStartRadio, 'pi-radio', () => startQuickRadio(song, `${song.title || 'Song'} radio`, false));
          if (ui.supportsRadioDiscovery) {
            addItem('discoveryRadio', W.menuDiscoveryRadio, 'pi-signal', () => startQuickRadio(song, `${song.title || 'Song'} radio`, true));
          }
        }
        if (song.albumId) {
          addItem('album', W.menuGoAlbum, 'pi-disc', () => {
            if (isOverlayActive($('immersive-view'))) setImmersiveOpen(false);
            navigateRoute({ name: 'album', id: String(song.albumId) });
          });
        }
        if (song.artistId) {
          addItem('artist', W.menuGoArtist, 'pi-users', () => {
            if (isOverlayActive($('immersive-view'))) setImmersiveOpen(false);
            navigateRoute({ name: 'artist', id: String(song.artistId) });
          });
        }
      }

      if (!rows.length) {
        if (isTrackMenuOpen()) closeTrackMenu();
        return;
      }

      if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
      if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
      if (typeof closeItemContextMenu === 'function') closeItemContextMenu();
      if (typeof setAccountMenuOpen === 'function' && isOverlayActive($('account-menu'))) {
        setAccountMenuOpen(false);
      }
      if (typeof manage !== 'undefined' && manage?.closePop) manage.closePop();
      if (typeof ui.closeSongsFilterMenu === 'function') ui.closeSongsFilterMenu();

      const headTitle = isRadio ? (song.name || 'Live Radio') : (song.title || 'Untitled');
      const headSub = isRadio
        ? 'Live Internet Radio'
        : [song.artist, song.album].filter(Boolean).join(' · ');
      const coverId = isRadio ? '' : (song.coverArt || song.albumId || song.id);
      const artUrl = coverId && typeof client?.coverArtUrl === 'function' ? client.coverArtUrl(coverId, 96) : '';
      const headArt = `<span class="item-menu-art" aria-hidden="true">${artUrl ? `<img src="${esc(artUrl)}" alt="" />` : `<svg class="ic"><use href="#${isRadio ? 'pi-radio' : 'pi-note'}"/></svg>`}</span>`;

      menu.innerHTML = `
        <div class="menu-head" aria-hidden="true">
          ${headArt}
          <span class="menu-head-text">
            <span class="menu-head-name">${esc(headTitle)}</span>
            ${headSub ? `<span class="menu-head-sub">${esc(headSub)}</span>` : ''}
          </span>
        </div>
        ${rows.length ? `<div class="menu-sep" role="separator"></div><div class="track-menu-list">${rows.join('')}</div>` : ''}`;

      if (trackMenuState?.triggerEl && trackMenuState.triggerEl !== trigger && typeof trackMenuState.triggerEl.setAttribute === 'function') {
        trackMenuState.triggerEl.setAttribute('aria-expanded', 'false');
      }
      trackMenuState = { actions, returnFocusTo, triggerEl: trigger, song };
      if (trigger && typeof trigger.setAttribute === 'function') {
        trigger.setAttribute('aria-expanded', 'true');
      }

      keepTrackMenu(menu, trigger);
      placeTrackMenu(menu, trigger);
    }

    function placeTrackMenu(menu, trigger) {
      menu.classList?.remove?.('is-open', 'is-closing', 'is-up');
      menu.hidden = false;
      const rect = trigger && typeof trigger.getBoundingClientRect === 'function'
        ? trigger.getBoundingClientRect()
        : { left: 16, right: 260, top: 16, bottom: 48 };
      const pos = computeTrackMenuPosition(
        rect,
        { width: menu.offsetWidth || 256, height: menu.offsetHeight || 260 },
        { width: window.innerWidth || 1280, height: window.innerHeight || 800 },
      );
      menu.style.right = '';
      menu.style.bottom = '';
      menu.style.width = `${pos.width}px`;
      menu.style.left = `${pos.left}px`;
      menu.style.top = `${pos.top}px`;
      menu.style.transformOrigin = pos.transformOrigin;
      menu.dataset.flipped = pos.flippedUp ? 'up' : 'down';
      if (pos.flippedUp) menu.classList?.add?.('is-up');
      else menu.classList?.remove?.('is-up');
      openOverlay(menu);

      const firstItem = menu.querySelector('.menu-item:not([hidden])');
      if (firstItem && typeof firstItem.focus === 'function') firstItem.focus({ preventScroll: true });
    }

    async function favoriteFromMenu(song, loved) {
      const set = async on => {
        if (!(await toggleStarSong(song.id, !on))) return false;
        song.starred = on ? new Date().toISOString() : undefined;
        return true;
      };
      if (!(await set(!loved))) return;
      toast(loved ? `Removed "${song.title}" from Favorites.` : `Added "${song.title}" to Favorites.`, 'info', {
        track: song,
        actionLabel: 'Undo',
        onAction: () => set(loved),
      });
    }

    function openPageMenu(trigger) {
      const menu = $('track-menu');
      const stage = $('main-stage');
      const buttons = [...(trigger?.closest?.('.detail-actions')?.querySelectorAll('.in-more') || [])];
      if (!menu || !buttons.length) return;
      const cover = stage.querySelector('.detail-art img')?.getAttribute('src') || '';
      const name = stage.querySelector('.detail-info h1')?.textContent || '';
      const by = stage.querySelector('.detail-byline')?.textContent?.trim() || '';
      const actions = new Map();
      const rows = buttons.map((btn, i) => {
        const danger = btn.classList.contains('btn-danger');
        const icon = btn.querySelector('use')?.getAttribute('href') || '#pi-trash';
        const kind = Object.keys(btn.dataset).sort().join();
        actions.set(String(i), from => {
          const now = [...(from?.closest?.('.detail-actions')?.querySelectorAll('.in-more') || [])];
          (now.find(b => Object.keys(b.dataset).sort().join() === kind) || btn).click();
        });
        return `${danger && i ? '<div class="menu-sep" role="separator"></div>' : ''}<button type="button" class="menu-item${danger ? ' is-danger' : ''}" role="menuitem" data-track-menu-action="${i}"><svg class="ic" aria-hidden="true"><use href="${esc(icon)}"/></svg><span>${esc(btn.textContent.trim())}</span></button>`;
      });
      menu.innerHTML = `
        <div class="menu-head" aria-hidden="true">
          <span class="item-menu-art">${cover ? `<img src="${esc(cover)}" alt="" />` : '<svg class="ic"><use href="#pi-disc"/></svg>'}</span>
          <span class="menu-head-text">
            <span class="menu-head-name">${esc(name)}</span>
            ${by ? `<span class="menu-head-sub">${esc(by)}</span>` : ''}
          </span>
        </div>
        <div class="menu-sep" role="separator"></div>
        <div class="track-menu-list">${rows.join('')}</div>`;
      trackMenuState = { actions, returnFocusTo: trigger, triggerEl: trigger, song: null };
      trigger.setAttribute('aria-expanded', 'true');
      keepTrackMenu(menu, trigger);
      placeTrackMenu(menu, trigger);
    }

    async function playArtistPage(btn, shuffle) {
      const artist = ui.detailArtist;
      if (!artist || btn.getAttribute('aria-busy') === 'true') return;
      btn.setAttribute('aria-busy', 'true');
      const nonce = ui.viewNonce;
      try {
        const songs = [];
        const albums = (artist.album || []).slice();
        while (albums.length && songs.length < SONGS_QUEUE_CAP) {
          const some = await Promise.all(albums.splice(0, 6).map(a => client.getAlbum(a.id)));
          some.forEach(a => songs.push(...(a?.song || [])));
        }
        if (nonce !== ui.viewNonce) return;
        if (!songs.length) {
          toast('No songs found to play.', 'error');
          return;
        }
        const order = shuffle ? root.OctoPlayerEngine.shuffledOrder(songs.length, -1).map(i => songs[i]) : songs;
        playTracksWithUndo(order.slice(0, SONGS_QUEUE_CAP), 0);
      } catch (err) {
        toast(err.message || "Couldn't play this artist.", 'error');
      } finally {
        btn.removeAttribute('aria-busy');
      }
    }

    function applyCoverArtFix(song) {
      const aliasIds = collectCoverAliasIds(song);
      const rev = Date.now();
      if (aliasIds.length && typeof client?.setCoverRevision === 'function') {
        client.setCoverRevision(aliasIds, rev);
      }
      if (typeof clearViewCache === 'function') clearViewCache();
      const snap = typeof engine?.getSnapshot === 'function' ? engine.getSnapshot() : null;
      const playing = snap?.track || null;
      if (playing) {
        const playingAliases = new Set(collectCoverAliasIds(playing));
        const touchesPlaying = aliasIds.some(id => playingAliases.has(id));
        if (touchesPlaying) {
          ui.lastArtId = '';
          const artId = playing.coverArt || playing.albumId || playing.id;
          if (typeof renderPlayerChrome === 'function') {
            renderPlayerChrome(snap);
          } else if (artId && typeof client?.coverArtUrl === 'function') {
            const smallUrl = client.coverArtUrl(artId, 160);
            const bigUrl = client.coverArtUrl(artId, 600);
            const dockArt = $('dock-art');
            if (dockArt && smallUrl) {
              dockArt.dataset.artUrl = smallUrl;
              dockArt.innerHTML = buildArtHtml(smallUrl, DEFAULT_ART_FALLBACK, { lazy: false });
            }
            const immArt = $('imm-art');
            if (immArt && bigUrl) {
              immArt.dataset.artUrl = bigUrl;
              immArt.innerHTML = buildArtHtml(bigUrl, DEFAULT_ART_FALLBACK, { lazy: false });
            }
            if (smallUrl && typeof applyNowPlayingLight === 'function') {
              applyNowPlayingLight(doc, smallUrl, typeof wash !== 'undefined' ? wash : null);
            }
          }
        }
      }
      return { aliasIds, rev };
    }

    async function applySongFixCompletion(song, fixSnap, { action = 'replace' } = {}) {
      if (!song || !song.id) return { reloaded: false };
      const songId = String(song.id);
      const rev = fixSnap?.revision || Date.now();
      if (typeof client?.setStreamRevision === 'function') {
        client.setStreamRevision(songId, rev);
      }
      if (typeof engine?.clearStagedIfSong === 'function') {
        engine.clearStagedIfSong(songId);
      }
      let fresh = null;
      if (typeof client?.getSong === 'function') {
        fresh = await client.getSong(songId).catch(() => null);
      }
      const merged = fresh ? { ...song, ...fresh } : song;
      if (fresh && typeof engine?.updateTrackMetadata === 'function') {
        engine.updateTrackMetadata(songId, fresh);
      }
      if (fresh && ui.stageTracks?.has?.(songId)) {
        ui.stageTracks.set(songId, { ...ui.stageTracks.get(songId), ...fresh });
      }
      if (fresh && Array.isArray(ui.detailSongs)) {
        for (const row of ui.detailSongs) {
          if (row && String(row.id) === songId) Object.assign(row, fresh);
        }
      }
      if (typeof clearViewCache === 'function') clearViewCache();
      const curTrack = typeof engine?.getSnapshot === 'function' ? engine.getSnapshot().track : null;
      const isPlayingFixed = Boolean(curTrack && String(curTrack.id) === songId);
      let reloaded = false;
      if (isPlayingFixed && typeof engine?.reloadCurrent === 'function') {
        const preservePosition = fixSnap?.reloadMode === 'keepPosition';
        reloaded = Boolean(engine.reloadCurrent({ preservePosition }));
      }
      const W = SONG_FIX_WORDS;
      if (typeof toast === 'function') {
        if (action === 'putBack') {
          toast(W.putBackToast, 'info', { track: merged });
        } else {
          const canUndo = fixSnap?.putBackAvailable !== false && typeof client?.fixSong === 'function';
          toast(`${W.replacedToastPrefix}${merged.title || 'song'}.`, 'info', {
            track: merged,
            actionLabel: canUndo ? W.undoAction : '',
            onAction: canUndo ? () => triggerPutBackFromToast(merged) : null,
          });
        }
      }
      return { reloaded, fresh: merged, rev };
    }

    async function triggerPutBackFromToast(song) {
      if (!song || !song.id || typeof client?.fixSong !== 'function') return;
      const W = SONG_FIX_WORDS;
      try {
        const res = await client.fixSong({ id: song.id, action: 'putBack' });
        const outcome = classifyFixSongState(res?.state);
        if (outcome === 'done') {
          await applySongFixCompletion(song, res, { action: 'putBack' });
          return;
        }
        if (outcome === 'active') {
          toast(res?.detail || W.putBackWorking, 'info', { track: song });
          return;
        }
        toast(res?.detail || W.failedDetail, 'error');
      } catch (err) {
        toast(err?.message || W.failedDetail, 'error');
      }
    }

    function openSongDetailsModal(song, { trigger = null, isRadio = false } = {}) {
      if (!song) return null;
      const W = SONG_FIX_WORDS;
      const coverId = song.coverArt || song.albumId || song.id;
      const artUrl = coverId && typeof client?.coverArtUrl === 'function' ? client.coverArtUrl(coverId, 160) : '';
      const isExt = typeof isExternalLive === 'function' ? isExternalLive(song) : isExternalItem(song);
      const formatText = formatCodecBadge(song) || (song.suffix ? String(song.suffix).toUpperCase() : W.detailsUnknown);
      const metaRows = [
        [W.detailsLabelArtist, song.artist || W.detailsUnknown],
        [W.detailsLabelAlbum, song.album || W.detailsUnknown],
        ...(song.track ? [[W.detailsLabelTrack, String(song.track)]] : []),
        ...(song.year ? [[W.detailsLabelYear, String(song.year)]] : []),
        ...(song.genre ? [[W.detailsLabelGenre, String(song.genre)]] : []),
        [W.detailsLabelLength, fmtTime(song.duration)],
        [W.detailsLabelFormat, formatText],
        [W.detailsLabelSource, isExt ? W.detailsOriginStream : W.detailsOriginLibrary],
      ];
      const canFix = canOfferSongFix(song, {
        supportsSongFix: Boolean(ui.supportsSongFix),
        supportsStreamVersions: Boolean(ui.supportsStreamVersions),
        isRadio: Boolean(isRadio),
      });
      const html = `
        <div class="song-details-head">
          <div class="song-details-art">${artUrl ? buildArtHtml(artUrl, DEFAULT_ART_FALLBACK, { lazy: false }) : '<svg class="ic" aria-hidden="true"><use href="#pi-note"/></svg>'}</div>
          <div class="song-details-meta">
            <div class="song-details-title">${esc(song.title || W.detailsUnknown)}</div>
            <div class="song-details-sub">${esc([song.artist, song.album].filter(Boolean).join(' · '))}</div>
          </div>
        </div>
        <div class="song-details-grid">
          ${metaRows.map(([k, v]) => `
            <span class="song-details-key">${esc(k)}</span>
            <span class="song-details-val">${esc(v)}</span>`).join('')}
        </div>
        <div class="song-details-actions">
          ${canFix ? `<button type="button" class="btn btn-primary" data-details-fix="1">${esc(W.detailsFixButton)}</button>` : ''}
          <button type="button" class="btn btn-ghost" data-close-modal="1">${esc(W.detailsCloseButton)}</button>
        </div>`;
      return openModal(W.detailsTitle, html, body => {
        body.onclick = ev => {
          if (ev.target.closest('[data-details-fix]')) {
            openSongFixModal(song, { trigger });
          }
        };
      }, { returnFocusTo: trigger });
    }

    function openSongFixModal(song, { trigger = null } = {}) {
      if (!song || !song.id) return null;
      const W = SONG_FIX_WORDS;
      const fixState = {
        sessionId: 0,
        song: { ...song },
        mode: 'loading',
        backMode: 'choose',
        options: null,
        selectedIssue: '',
        selectedMismatch: '',
        requestNote: '',
        errorBanner: '',
        connBanner: '',
        busyAction: '',
        status: null,
        pollTimer: null,
        pollStartedAt: 0,
        streamVersions: null,
        streamLoading: false,
        streamError: '',
        lyricsData: null,
        lyricsLoading: false,
        lyricsError: '',
        manualSearchId: '',
        manualFound: null,
        manualLoading: false,
        manualError: '',
        manualPollTimer: null,
        manualConfirm: null,
        metaNotice: '',
        metaNoticeTone: 'ok',
        metaSuggestions: null,
        metaBusy: '',
        closed: false,
      };

      const clearTimers = () => {
        if (fixState.pollTimer !== null) {
          clearTimeout(fixState.pollTimer);
          fixState.pollTimer = null;
        }
        if (fixState.manualPollTimer !== null) {
          clearTimeout(fixState.manualPollTimer);
          fixState.manualPollTimer = null;
        }
      };

      const isAlive = () => !fixState.closed && fixState.sessionId > 0 && fixState.sessionId === ui.modalSessionId;

      const stageTextFor = snap => {
        if (snap?.stageText) return String(snap.stageText);
        const st = String(snap?.state || '').toLowerCase();
        if (st === 'queued' || st === 'pending') return W.queuedStage;
        if (st === 'downloading') return W.downloadingStage;
        if (st === 'checking' || st === 'verifying') return W.checkingStage;
        if (st === 'replacing' || st === 'importing') return W.replacingStage;
        return W.searchingStage;
      };

      const renderTrackStrip = () => {
        const coverId = fixState.song.coverArt || fixState.song.albumId || fixState.song.id;
        const artUrl = coverId && typeof client?.coverArtUrl === 'function' ? client.coverArtUrl(coverId, 96) : '';
        const sub = [fixState.song.artist, fixState.song.album].filter(Boolean).join(' · ');
        return `
          <div class="fix-track-strip">
            <div class="fix-track-art">${artUrl ? buildArtHtml(artUrl, DEFAULT_ART_FALLBACK, { lazy: false }) : '<svg class="ic" aria-hidden="true"><use href="#pi-note"/></svg>'}</div>
            <div class="fix-track-meta">
              <div class="fix-track-title">${esc(fixState.song.title || W.detailsUnknown)}</div>
              ${sub ? `<div class="fix-track-sub">${esc(sub)}</div>` : ''}
            </div>
          </div>`;
      };

      const renderMismatchChips = () => {
        const chips = [
          ['clean', W.mismatchClean],
          ['liveOrAcoustic', W.mismatchLive],
          ['remixOrSpeed', W.mismatchRemix],
          ['differentSong', W.mismatchDifferent],
        ];
        return `
          <div class="fix-subpanel" data-fix-mismatch-panel="1">
            <div class="fix-subpanel-label">${esc(W.mismatchPrompt)}</div>
            <div class="fix-chips">
              ${chips.map(([key, label]) => {
                const selected = fixState.selectedMismatch === key;
                return `<button type="button" class="fix-chip${selected ? ' is-selected' : ''}" data-fix-mismatch="${esc(key)}" aria-pressed="${selected}">${selected ? '<svg class="ic" aria-hidden="true"><use href="#pi-check"/></svg>' : ''}<span>${esc(label)}</span></button>`;
              }).join('')}
            </div>
          </div>`;
      };

      const renderMetadataActions = (opts) => {
        const paths = opts?.metadataPaths || {};
        const buttons = [];
        if (paths.canChooseLyrics !== false && (paths.canChooseLyrics || ui.supportsLyricsChoice || opts?.canEditMetadata || opts?.canReplace || opts?.canRequestFix)) {
          buttons.push(`<button type="button" class="fix-meta-btn" data-fix-meta="lyrics"${fixState.metaBusy ? ' disabled' : ''}><svg class="ic" aria-hidden="true"><use href="#pi-lyrics"/></svg><span>${esc(W.metaChooseLyrics)}</span></button>`);
        }
        if (paths.canLookupTags === true || (paths.canLookupTags !== false && opts?.canEditMetadata)) {
          buttons.push(`<button type="button" class="fix-meta-btn" data-fix-meta="lookup"${fixState.metaBusy ? ' disabled' : ''}><svg class="ic" aria-hidden="true"><use href="#pi-tag"/></svg><span>${esc(fixState.metaBusy === 'lookup' ? W.metaLookingUpTags : W.metaLookupTags)}</span></button>`);
        }
        if (paths.canSwapCover === true || (paths.canSwapCover !== false && opts?.canEditMetadata)) {
          buttons.push(`<button type="button" class="fix-meta-btn" data-fix-meta="cover"${fixState.metaBusy ? ' disabled' : ''}><svg class="ic" aria-hidden="true"><use href="#pi-image"/></svg><span>${esc(fixState.metaBusy === 'cover' ? W.metaFixingCover : W.metaFixCover)}</span></button>`);
        }
        if (canShowOpenInManage(opts, Boolean(ui.supportsManage))) {
          buttons.push(`<button type="button" class="fix-meta-btn" data-fix-meta="manage"><svg class="ic" aria-hidden="true"><use href="#pi-sliders"/></svg><span>${esc(W.metaOpenManage)}</span></button>`);
        }
        const suggest = fixState.metaSuggestions;
        const suggestHtml = suggest && Array.isArray(suggest.diffs) && suggest.diffs.length > 0
          ? `
            <div class="fix-meta-suggest" data-fix-tag-suggestions="1">
              <div class="fix-meta-suggest-head">
                <span class="fix-subpanel-label">${esc(W.metaTagsSuggestHeading)}</span>
                ${suggest.source ? `<span class="fix-version-tag">${esc(suggest.source)}</span>` : ''}
              </div>
              <div class="fix-meta-diff-list">
                ${suggest.diffs.map(d => `
                  <div class="fix-meta-diff-row" data-fix-tag-field="${esc(d.key)}">
                    <span class="fix-meta-diff-key">${esc(d.label)}</span>
                    <span class="fix-meta-diff-vals">
                      ${d.from ? `<span class="fix-meta-diff-from">${esc(d.from)}</span><span class="fix-meta-diff-arrow" aria-hidden="true">&#8594;</span>` : ''}
                      <span class="fix-meta-diff-to">${esc(d.to)}</span>
                    </span>
                  </div>`).join('')}
              </div>
              <div class="fix-meta-suggest-actions">
                <button type="button" class="btn btn-primary btn-sm" data-fix-apply-tags="1"${fixState.metaBusy ? ' disabled' : ''}>${esc(fixState.metaBusy === 'retag' ? W.metaTagsApplying : W.metaTagsApplyButton)}</button>
              </div>
            </div>`
          : '';
        if (!buttons.length && !fixState.metaNotice && !suggestHtml) return '';
        const noticeClass = fixState.metaNoticeTone === 'ok' ? 'fix-banner is-ok' : 'fix-banner';
        return `
          <div class="fix-subpanel" data-fix-meta-panel="1">
            ${buttons.length ? `<div class="fix-meta-actions">${buttons.join('')}</div>` : ''}
            ${suggestHtml}
            ${fixState.metaNotice ? `<div class="${noticeClass}" data-fix-meta-notice="1">${esc(fixState.metaNotice)}</div>` : ''}
          </div>`;
      };

      const renderIssueCard = (key, title, sub, extraHtml = '') => {
        const selected = fixState.selectedIssue === key;
        return `
          <button type="button" class="fix-option${selected ? ' is-selected' : ''}" data-fix-issue="${esc(key)}" aria-pressed="${selected}">
            <span class="fix-option-copy">
              <span class="fix-option-title">${esc(title)}</span>
              <span class="fix-option-sub">${esc(sub)}</span>
            </span>
            <span class="fix-option-check" aria-hidden="true"><svg class="ic"><use href="#pi-check"/></svg></span>
          </button>
          ${selected ? extraHtml : ''}`;
      };

      const buildModalHtml = () => {
        const opts = fixState.options;
        let scrollHtml = renderTrackStrip();
        let footerHtml = `<button type="button" class="btn btn-ghost" data-close-modal="1">${esc(W.cancelButton)}</button>`;

        if (fixState.errorBanner) {
          scrollHtml += `<div class="fix-banner is-error" role="alert" data-fix-error-banner="1">${esc(fixState.errorBanner)}</div>`;
        }
        if (fixState.connBanner) {
          scrollHtml += `<div class="fix-banner is-warn" role="status" data-fix-conn-banner="1">${esc(fixState.connBanner)}</div>`;
        }

        if (fixState.mode === 'loading') {
          scrollHtml += `
            <div class="fix-progress-card">
              <div class="fix-progress-head">
                <span class="fix-spinner" aria-hidden="true"></span>
                <span>${esc(W.loadingOptions)}</span>
              </div>
            </div>`;
        } else if (fixState.mode === 'offline') {
          scrollHtml += `<div class="fix-banner is-warn">${esc(W.offlineNotice)}</div>`;
          footerHtml = `<button type="button" class="btn btn-primary" data-close-modal="1">${esc(W.doneButton)}</button>`;
        } else if (fixState.mode === 'unsupported') {
          scrollHtml += `<div class="fix-banner">${esc(W.unsupportedReason)}</div>`;
          footerHtml = `<button type="button" class="btn btn-primary" data-close-modal="1">${esc(W.doneButton)}</button>`;
        } else if (fixState.mode === 'loadError') {
          scrollHtml += `<div class="fix-banner is-error">${esc(fixState.errorBanner || W.loadOptionsError)}</div>`;
          footerHtml = `
            <button type="button" class="btn btn-ghost" data-close-modal="1">${esc(W.cancelButton)}</button>
            <button type="button" class="btn btn-primary" data-fix-retry-options="1">${esc(W.retryButton)}</button>`;
        } else if (fixState.mode === 'choose') {
          if (opts?.putBack?.available) {
            const pbSummary = opts.putBack.summary
              || [opts.putBack.wasSummary, opts.putBack.nowSummary].filter(Boolean).join(' -> ')
              || W.putBackFallbackSummary;
            scrollHtml += `
              <div class="fix-putback-card" data-fix-putback-card="1">
                <div class="fix-putback-copy">
                  <span class="fix-putback-title"><svg class="ic" aria-hidden="true"><use href="#pi-undo"/></svg><span>${esc(W.putBackTitle)}</span></span>
                  <span class="fix-putback-sub">${esc(pbSummary)}</span>
                </div>
                <button type="button" class="btn btn-primary btn-sm" data-fix-put-back="1"${fixState.busyAction ? ' disabled' : ''}>${esc(fixState.busyAction === 'putBack' ? W.putBackWorking : W.putBackAction)}</button>
              </div>`;
          }

          if (opts?.canReplace) {
            scrollHtml += `<p class="fix-prompt">${esc(W.modalPrompt)}</p>`;
            scrollHtml += `<div class="fix-options">
              ${renderIssueCard('instrumental', W.issueInstrumentalTitle, W.issueInstrumentalSub)}
              ${renderIssueCard('wrongVersion', W.issueWrongVersionTitle, W.issueWrongVersionSub, renderMismatchChips())}
              ${renderIssueCard('qualityGlitch', W.issueQualityTitle, W.issueQualitySub)}
              ${renderIssueCard('metadata', W.issueMetadataTitle, W.issueMetadataSub, renderMetadataActions(opts))}
            </div>`;
            const audioPicked = fixState.selectedIssue === 'instrumental'
              || fixState.selectedIssue === 'wrongVersion'
              || fixState.selectedIssue === 'qualityGlitch';
            footerHtml = `
              <button type="button" class="btn btn-ghost fix-footer-spacer" data-close-modal="1">${esc(W.cancelButton)}</button>
              ${audioPicked && opts.canPickManually !== false ? `<button type="button" class="btn btn-ghost" data-fix-manual="1"${fixState.busyAction ? ' disabled' : ''}>${esc(W.pickManually)}</button>` : ''}
              ${audioPicked ? `<button type="button" class="btn btn-primary" data-fix-submit="1"${fixState.busyAction ? ' disabled' : ''}>${esc(fixState.busyAction === 'replace' ? W.startingFix : W.findAndReplace)}</button>` : ''}`;
          } else if (opts?.canRequestFix && !opts?.canReplace) {
            scrollHtml += `<p class="fix-prompt">${esc(W.requestHeading)}</p>`;
            scrollHtml += `<p class="fix-muted">${esc(W.requestSub)}</p>`;
            scrollHtml += `<div class="fix-options">
              ${renderIssueCard('instrumental', W.issueInstrumentalTitle, W.issueInstrumentalSub)}
              ${renderIssueCard('wrongVersion', W.issueWrongVersionTitle, W.issueWrongVersionSub, renderMismatchChips())}
              ${renderIssueCard('qualityGlitch', W.issueQualityTitle, W.issueQualitySub)}
            </div>`;
            scrollHtml += `
              <div class="fix-note-field">
                <label for="fix-request-note">${esc(W.requestNoteLabel)}</label>
                <textarea id="fix-request-note" data-fix-request-note="1" placeholder="${esc(W.requestNotePlaceholder)}">${esc(fixState.requestNote)}</textarea>
              </div>`;
            const extraMeta = renderMetadataActions({
              ...opts,
              canEditMetadata: false,
              canOpenManage: false,
              metadataPaths: { canChooseLyrics: Boolean(opts.metadataPaths?.canChooseLyrics) },
            });
            if (extraMeta) scrollHtml += extraMeta;
            const canSubmitReq = Boolean(fixState.selectedIssue) && !fixState.busyAction;
            footerHtml = `
              <button type="button" class="btn btn-ghost fix-footer-spacer" data-close-modal="1">${esc(W.cancelButton)}</button>
              <button type="button" class="btn btn-primary" data-fix-request-submit="1"${canSubmitReq ? '' : ' disabled'}>${esc(fixState.busyAction === 'requestFix' ? W.requestSending : W.requestSubmit)}</button>`;
          } else {
            scrollHtml += `<div class="fix-banner" data-fix-role-reason="1">${esc(opts?.roleReason || W.noPermissionFallback)}</div>`;
            const allowedMeta = renderMetadataActions(opts);
            if (allowedMeta) scrollHtml += allowedMeta;
            footerHtml = `<button type="button" class="btn btn-primary" data-close-modal="1">${esc(W.doneButton)}</button>`;
          }
        } else if (fixState.mode === 'progress') {
          const snap = fixState.status || {};
          const idx = Number(snap.candidateIndex) || 0;
          const total = Number(snap.candidateTotal) || 0;
          const counter = idx > 0 && total > 0 ? `${W.candidateCounterPrefix}${idx}${W.candidateCounterJoin}${total}` : '';
          scrollHtml += `
            <div class="fix-progress-card" data-fix-progress="1">
              <div class="fix-progress-head">
                <span class="fix-spinner" aria-hidden="true"></span>
                <span>${esc(stageTextFor(snap))}</span>
              </div>
              ${counter ? `<p class="fix-muted">${esc(counter)}</p>` : ''}
              ${snap.detail ? `<p class="fix-muted">${esc(snap.detail)}</p>` : ''}
            </div>`;
          footerHtml = `<button type="button" class="btn btn-ghost" data-close-modal="1">${esc(W.doneButton)}</button>`;
        } else if (fixState.mode === 'done') {
          const snap = fixState.status || {};
          scrollHtml += `
            <div class="fix-outcome-card" data-fix-outcome="done">
              <h4 class="fix-outcome-title">${esc(W.fixedHeadline)}</h4>
              <p class="fix-muted">${esc(snap.detail || W.fixedDetail)}</p>
            </div>`;
          footerHtml = `
            ${snap.putBackAvailable ? `<button type="button" class="btn btn-ghost fix-footer-spacer" data-fix-put-back="1"${fixState.busyAction ? ' disabled' : ''}>${esc(W.putBackAction)}</button>` : ''}
            <button type="button" class="btn btn-primary" data-close-modal="1">${esc(W.doneButton)}</button>`;
        } else if (fixState.mode === 'requested') {
          const snap = fixState.status || {};
          scrollHtml += `
            <div class="fix-outcome-card" data-fix-outcome="requested">
              <h4 class="fix-outcome-title">${esc(W.requestSentHeadline)}</h4>
              <p class="fix-muted">${esc(snap.detail || W.requestSentDetail)}</p>
            </div>`;
          footerHtml = `<button type="button" class="btn btn-primary" data-close-modal="1">${esc(W.doneButton)}</button>`;
        } else if (fixState.mode === 'notFound') {
          const snap = fixState.status || {};
          scrollHtml += `
            <div class="fix-outcome-card" data-fix-outcome="notFound">
              <h4 class="fix-outcome-title">${esc(W.notFoundHeadline)}</h4>
              <p class="fix-muted">${esc(snap.detail || W.notFoundDetail)}</p>
            </div>`;
          footerHtml = `
            <button type="button" class="btn btn-ghost fix-footer-spacer" data-close-modal="1">${esc(W.doneButton)}</button>
            ${opts?.canPickManually !== false ? `<button type="button" class="btn btn-primary" data-fix-manual="1">${esc(W.pickManually)}</button>` : ''}`;
        } else if (fixState.mode === 'failed') {
          const snap = fixState.status || {};
          scrollHtml += `
            <div class="fix-outcome-card" data-fix-outcome="failed">
              <h4 class="fix-outcome-title">${esc(W.failedHeadline)}</h4>
              <p class="fix-muted">${esc(snap.detail || W.failedDetail)}</p>
            </div>`;
          footerHtml = `
            <button type="button" class="btn btn-ghost fix-footer-spacer" data-fix-back="choose">${esc(W.backButton)}</button>
            ${opts?.canPickManually !== false ? `<button type="button" class="btn btn-ghost" data-fix-manual="1">${esc(W.pickManually)}</button>` : ''}
            <button type="button" class="btn btn-primary" data-close-modal="1">${esc(W.doneButton)}</button>`;
        } else if (fixState.mode === 'stream') {
          scrollHtml += `<p class="fix-prompt">${esc(W.streamHeading)}</p>`;
          scrollHtml += `<p class="fix-muted">${esc(W.streamSub)}</p>`;
          if (fixState.streamError) {
            scrollHtml += `<div class="fix-banner is-error">${esc(fixState.streamError)}</div>`;
          }
          if (fixState.streamLoading) {
            scrollHtml += `
              <div class="fix-progress-card">
                <div class="fix-progress-head">
                  <span class="fix-spinner" aria-hidden="true"></span>
                  <span>${esc(W.streamLoading)}</span>
                </div>
              </div>`;
          } else {
            const sv = fixState.streamVersions || {};
            const currentVid = String(sv.playing?.videoId || '').trim();
            const otherVersions = Array.isArray(sv.version) ? sv.version : [];
            const hasPlayingInList = Boolean(currentVid && otherVersions.some(v => String(v?.videoId || '').trim() === currentVid));
            const versions = currentVid && !hasPlayingInList
              ? [sv.playing, ...otherVersions]
              : otherVersions;
            if (!versions.length) {
              scrollHtml += `<div class="fix-banner">${esc(W.streamEmpty)}</div>`;
            } else {
              scrollHtml += `<div class="fix-version-list" data-fix-stream-list="1">
                ${versions.map(v => {
                  const vid = String(v?.videoId || '').trim();
                  const active = Boolean(currentVid && vid === currentVid);
                  const meta = [v?.channel, v?.duration ? fmtTime(v.duration) : ''].filter(Boolean).join(' · ');
                  return `
                    <button type="button" class="fix-version-row${active ? ' is-selected' : ''}" data-fix-stream-video="${esc(vid)}" aria-pressed="${active}"${fixState.busyAction ? ' disabled' : ''}>
                      <span class="fix-version-main">
                        <span class="fix-version-title">${esc(v?.title || vid)}</span>
                        ${meta ? `<span class="fix-version-sub">${esc(meta)}</span>` : ''}
                      </span>
                      ${active ? `<span class="fix-version-tag">${esc(W.streamCurrentBadge)}</span>` : ''}
                      <span class="fix-option-check" aria-hidden="true"><svg class="ic"><use href="#pi-check"/></svg></span>
                    </button>`;
                }).join('')}
              </div>`;
            }
          }
          footerHtml = `
            <button type="button" class="fix-link-btn fix-footer-spacer" data-fix-meta="lyrics">${esc(W.streamWrongLyrics)}</button>
            <button type="button" class="btn btn-ghost" data-fix-stream-reset="1"${fixState.busyAction ? ' disabled' : ''}>${esc(W.streamResetPick)}</button>
            <button type="button" class="btn btn-primary" data-close-modal="1">${esc(W.doneButton)}</button>`;
        } else if (fixState.mode === 'lyrics') {
          scrollHtml += `<p class="fix-prompt">${esc(W.lyricsHeading)}</p>`;
          if (fixState.lyricsError) {
            scrollHtml += `<div class="fix-banner is-error">${esc(fixState.lyricsError)}</div>`;
          }
          if (fixState.lyricsLoading) {
            scrollHtml += `
              <div class="fix-progress-card">
                <div class="fix-progress-head">
                  <span class="fix-spinner" aria-hidden="true"></span>
                  <span>${esc(W.lyricsLoading)}</span>
                </div>
              </div>`;
          } else {
            const ld = fixState.lyricsData || {};
            const currentChoice = String(ld.choice || 'auto');
            const list = Array.isArray(ld.candidate) ? ld.candidate : [];
            scrollHtml += `<div class="fix-version-list" data-fix-lyrics-list="1">
              <button type="button" class="fix-version-row${currentChoice === 'auto' ? ' is-selected' : ''}" data-fix-lyrics-choice="auto" aria-pressed="${currentChoice === 'auto'}"${fixState.busyAction ? ' disabled' : ''}>
                <span class="fix-version-main"><span class="fix-version-title">${esc(W.lyricsAuto)}</span></span>
                <span class="fix-option-check" aria-hidden="true"><svg class="ic"><use href="#pi-check"/></svg></span>
              </button>
              ${list.map(c => {
                const cid = String(c.id || '');
                const selected = Boolean(c.chosen || (cid && cid === currentChoice));
                const sub = [c.artist, c.source, c.duration ? fmtTime(c.duration) : ''].filter(Boolean).join(' · ');
                const kind = String(c.kind || '').toLowerCase();
                const kindTag = kind === 'word'
                  ? W.lyricsWordSyncedTag
                  : (kind === 'line' || kind === 'synced')
                    ? W.lyricsSyncedTag
                    : kind === 'instrumental'
                      ? W.lyricsInstrumentalTag
                      : W.lyricsPlainTag;
                return `
                  <button type="button" class="fix-version-row${selected ? ' is-selected' : ''}" data-fix-lyrics-choice="${esc(cid)}" aria-pressed="${selected}"${fixState.busyAction ? ' disabled' : ''}>
                    <span class="fix-version-main">
                      <span class="fix-version-title">${esc(c.title || fixState.song.title || cid)}</span>
                      ${sub ? `<span class="fix-version-sub">${esc(sub)}</span>` : ''}
                    </span>
                    <span class="fix-version-tag">${esc(kindTag)}</span>
                    <span class="fix-option-check" aria-hidden="true"><svg class="ic"><use href="#pi-check"/></svg></span>
                  </button>`;
              }).join('')}
              <button type="button" class="fix-version-row${currentChoice === 'none' ? ' is-selected' : ''}" data-fix-lyrics-choice="none" aria-pressed="${currentChoice === 'none'}"${fixState.busyAction ? ' disabled' : ''}>
                <span class="fix-version-main"><span class="fix-version-title">${esc(W.lyricsHide)}</span></span>
                <span class="fix-option-check" aria-hidden="true"><svg class="ic"><use href="#pi-check"/></svg></span>
              </button>
            </div>`;
            if (!list.length) {
              scrollHtml += `<p class="fix-muted">${esc(W.lyricsEmpty)}</p>`;
            }
          }
          footerHtml = `
            <button type="button" class="btn btn-ghost fix-footer-spacer" data-fix-back="${esc(fixState.backMode)}">${esc(W.backButton)}</button>
            <button type="button" class="btn btn-primary" data-close-modal="1">${esc(W.doneButton)}</button>`;
        } else if (fixState.mode === 'manual') {
          scrollHtml += `<p class="fix-prompt">${esc(W.manualHeading)}</p>`;
          if (fixState.manualError) {
            scrollHtml += `<div class="fix-banner is-error">${esc(fixState.manualError)}</div>`;
          }
          if (fixState.manualConfirm) {
            const confirmBtnLabel = fixState.manualConfirm.ready ? W.manualReadyButton : W.manualConfirmButton;
            const confirmBannerClass = fixState.manualConfirm.ready ? 'fix-banner' : 'fix-banner is-warn';
            scrollHtml += `
              <div class="${confirmBannerClass}">
                <div>${esc(fixState.manualConfirm.detail || W.manualHeading)}</div>
                <div style="margin-top:8px">
                  <button type="button" class="btn btn-primary btn-sm" data-fix-manual-confirm="1"${fixState.busyAction ? ' disabled' : ''}>${esc(confirmBtnLabel)}</button>
                </div>
              </div>`;
          }
          const found = fixState.manualFound || {};
          const candidates = Array.isArray(found.candidate) ? found.candidate : [];
          if (fixState.manualLoading && !candidates.length) {
            scrollHtml += `
              <div class="fix-progress-card">
                <div class="fix-progress-head">
                  <span class="fix-spinner" aria-hidden="true"></span>
                  <span>${esc(W.manualSearching)}</span>
                </div>
              </div>`;
          } else if (!candidates.length) {
            scrollHtml += `<div class="fix-banner">${esc(W.manualEmpty)}</div>`;
          } else {
            scrollHtml += `<div class="fix-version-list" data-fix-manual-list="1">
              ${candidates.map((c, idx) => {
                const title = c.title || c.file || fixState.song.title || `Copy ${idx + 1}`;
                const sub = [c.quality || c.format, c.length ? fmtTime(c.length) : '', c.source, c.peer].filter(Boolean).join(' · ');
                return `
                  <button type="button" class="fix-version-row" data-fix-manual-pick="${idx}" data-fix-manual-copy="${esc(c.id || c.copy || '')}"${fixState.busyAction ? ' disabled' : ''}>
                    <span class="fix-version-main">
                      <span class="fix-version-title">${esc(title)}</span>
                      ${sub ? `<span class="fix-version-sub">${esc(sub)}</span>` : ''}
                    </span>
                    <span class="fix-version-tag">${esc(W.manualPickButton)}</span>
                  </button>`;
              }).join('')}
            </div>`;
          }
          footerHtml = `
            <button type="button" class="btn btn-ghost fix-footer-spacer" data-fix-back="choose">${esc(W.backButton)}</button>
            <button type="button" class="btn btn-primary" data-close-modal="1">${esc(W.doneButton)}</button>`;
        }

        return `<div class="fix-scroll">${scrollHtml}</div><div class="fix-footer">${footerHtml}</div>`;
      };

      const render = () => {
        if (!isAlive()) return;
        const body = $('modal-body');
        if (!body) return;
        const noteEl = body.querySelector?.('[data-fix-request-note]');
        const hadNoteFocus = Boolean(noteEl && doc.activeElement === noteEl);
        const selStart = hadNoteFocus ? noteEl.selectionStart : null;
        const selEnd = hadNoteFocus ? noteEl.selectionEnd : null;
        body.innerHTML = buildModalHtml();
        const nextNote = body.querySelector?.('[data-fix-request-note]');
        if (nextNote) {
          nextNote.addEventListener?.('input', ev => {
            fixState.requestNote = String(ev.target.value || '');
          });
          if (hadNoteFocus && typeof nextNote.focus === 'function') {
            nextNote.focus();
            if (typeof selStart === 'number' && typeof nextNote.setSelectionRange === 'function') {
              try { nextNote.setSelectionRange(selStart, selEnd ?? selStart); } catch {}
            }
          }
        }
      };

      const startFixPolling = (fixId, { action = 'replace' } = {}) => {
        clearTimers();
        fixState.pollStartedAt = Date.now();
        const schedule = () => {
          if (!isAlive()) return;
          fixState.pollTimer = setTimeout(async () => {
            fixState.pollTimer = null;
            if (!isAlive()) return;
            if ((Date.now() - fixState.pollStartedAt) >= SONG_FIX_MAX_POLL_MS) {
              fixState.connBanner = W.pollTimedOut;
              render();
              return;
            }
            try {
              const snap = await client.getSongFixStatus({ fixId: fixId || undefined, id: fixState.song.id });
              if (!isAlive()) return;
              fixState.connBanner = '';
              if (snap) {
                fixState.status = snap;
                const outcome = classifyFixSongState(snap.state);
                if (outcome === 'done') {
                  fixState.mode = 'done';
                  render();
                  await applySongFixCompletion(fixState.song, snap, { action });
                  return;
                }
                if (outcome === 'notFound') {
                  fixState.mode = 'notFound';
                  render();
                  return;
                }
                if (outcome === 'failed') {
                  fixState.mode = 'failed';
                  render();
                  return;
                }
                if (outcome === 'requested') {
                  fixState.mode = 'requested';
                  render();
                  return;
                }
              }
              render();
              schedule();
            } catch {
              if (!isAlive()) return;
              fixState.connBanner = W.lostConnection;
              render();
              schedule();
            }
          }, SONG_FIX_POLL_MS);
        };
        schedule();
      };

      const loadStreamVersions = async () => {
        fixState.streamLoading = true;
        fixState.streamError = '';
        render();
        try {
          const data = await client.getStreamVersions(fixState.song.id);
          if (!isAlive()) return;
          fixState.streamVersions = data;
          fixState.streamLoading = false;
          render();
        } catch (err) {
          if (!isAlive()) return;
          fixState.streamLoading = false;
          fixState.streamError = err?.message || W.streamError;
          render();
        }
      };

      const pickStreamVersion = async choice => {
        if (!choice || fixState.busyAction) return;
        fixState.busyAction = 'stream';
        fixState.streamError = '';
        render();
        try {
          const updated = await client.setStreamVersion({ id: fixState.song.id, choice });
          if (!isAlive()) return;
          fixState.busyAction = '';
          if (updated) fixState.streamVersions = updated;
          const rev = Date.now();
          const allIds = Array.from(new Set([fixState.song.id, ...((updated?.ids) || [])].filter(Boolean)));
          for (const aid of allIds) {
            client.setStreamRevision?.(aid, rev);
            engine.clearStagedIfSong?.(aid);
          }
          const curId = String(engine.getSnapshot?.()?.track?.id || '');
          if (curId && allIds.some(aid => String(aid) === curId)) {
            engine.reloadCurrent?.({ preservePosition: false });
          }
          toast(W.streamUpdatedToast, 'info', { track: fixState.song });
          render();
        } catch (err) {
          if (!isAlive()) return;
          fixState.busyAction = '';
          fixState.streamError = err?.message || W.streamPickError;
          render();
        }
      };

      const loadLyricsChoices = async () => {
        fixState.backMode = fixState.mode === 'stream' ? 'stream' : 'choose';
        fixState.mode = 'lyrics';
        fixState.lyricsLoading = true;
        fixState.lyricsError = '';
        render();
        try {
          const data = await client.getLyricsCandidates(fixState.song.id);
          if (!isAlive()) return;
          fixState.lyricsData = data;
          fixState.lyricsLoading = false;
          render();
        } catch (err) {
          if (!isAlive()) return;
          fixState.lyricsLoading = false;
          fixState.lyricsError = err?.message || W.lyricsApplyError;
          render();
        }
      };

      const pickLyricsChoice = async choice => {
        if (!choice || fixState.busyAction) return;
        fixState.busyAction = 'lyrics';
        fixState.lyricsError = '';
        render();
        try {
          await client.setLyricsChoice({ id: fixState.song.id, choice });
          if (!isAlive()) return;
          fixState.busyAction = '';
          if (fixState.lyricsData) {
            fixState.lyricsData = {
              ...fixState.lyricsData,
              choice,
              candidate: (fixState.lyricsData.candidate || []).map(c => ({ ...c, chosen: String(c.id) === String(choice) })),
            };
          }
          const curTrack = engine.getSnapshot?.()?.track;
          if (curTrack && String(curTrack.id) === String(fixState.song.id) && typeof loadLyricsForTrack === 'function') {
            loadLyricsForTrack(fixState.song.id);
          }
          toast(W.lyricsAppliedToast, 'info', { track: fixState.song });
          render();
        } catch (err) {
          if (!isAlive()) return;
          fixState.busyAction = '';
          fixState.lyricsError = err?.message || W.lyricsApplyError;
          render();
        }
      };

      const pollManualSearch = searchId => {
        if (fixState.manualPollTimer !== null) {
          clearTimeout(fixState.manualPollTimer);
          fixState.manualPollTimer = null;
        }
        fixState.manualPollTimer = setTimeout(async () => {
          fixState.manualPollTimer = null;
          if (!isAlive() || fixState.mode !== 'manual') return;
          try {
            const found = await client.getFoundSongs(searchId);
            if (!isAlive() || fixState.mode !== 'manual') return;
            fixState.manualFound = found;
            const st = String(found?.state || '').toLowerCase();
            if (st === 'searching' || st === 'running' || st === 'queued') {
              fixState.manualLoading = true;
              render();
              pollManualSearch(searchId);
            } else {
              fixState.manualLoading = false;
              render();
            }
          } catch (err) {
            if (!isAlive() || fixState.mode !== 'manual') return;
            fixState.manualLoading = false;
            fixState.manualError = err?.message || W.manualError;
            render();
          }
        }, SONG_FIX_POLL_MS);
      };

      const startManualPick = async () => {
        if (fixState.busyAction) return;
        clearTimers();
        fixState.mode = 'manual';
        fixState.manualLoading = true;
        fixState.manualError = '';
        fixState.manualConfirm = null;
        fixState.manualFound = null;
        render();
        try {
          let searchId = '';
          if (fixState.selectedIssue && typeof client.fixSong === 'function') {
            const res = await client.fixSong({
              id: fixState.song.id,
              action: 'replace',
              issue: fixState.selectedIssue,
              mismatch: fixState.selectedIssue === 'wrongVersion' ? fixState.selectedMismatch : undefined,
              manualPick: true,
            });
            if (!isAlive()) return;
            searchId = String(res?.searchId || '');
          }
          if (!searchId && typeof client.findSongs === 'function') {
            const found = await client.findSongs(fixState.song.id);
            if (!isAlive()) return;
            fixState.manualFound = found;
            searchId = String(found?.id || '');
          }
          fixState.manualSearchId = searchId;
          if (searchId && typeof client.getFoundSongs === 'function') {
            const snap = await client.getFoundSongs(searchId).catch(() => fixState.manualFound);
            if (!isAlive()) return;
            fixState.manualFound = snap;
            const st = String(snap?.state || '').toLowerCase();
            if (st === 'searching' || st === 'running' || st === 'queued') {
              pollManualSearch(searchId);
            } else {
              fixState.manualLoading = false;
            }
          } else {
            fixState.manualLoading = false;
          }
          render();
        } catch (err) {
          if (!isAlive()) return;
          fixState.manualLoading = false;
          fixState.manualError = err?.message || W.manualError;
          render();
        }
      };

      const submitManualPick = async (index, copy, anyway = false) => {
        if (!fixState.manualSearchId || fixState.busyAction) return;
        fixState.busyAction = 'manualPick';
        fixState.manualError = '';
        render();
        try {
          const pick = await client.pickFoundSong({
            searchId: fixState.manualSearchId,
            index,
            copy: copy || undefined,
            anyway,
          });
          if (!isAlive()) return;
          fixState.busyAction = '';
          const st = String(pick?.state || '').toLowerCase();
          if (st === 'confirm' || st === 'ready') {
            fixState.manualConfirm = { index, copy, detail: pick.detail || '', ready: st === 'ready' };
            render();
            return;
          }
          fixState.manualConfirm = null;
          if (st === 'done' || st === 'applied') {
            fixState.status = { ...pick, state: 'done', detail: pick?.detail || W.fixedDetail };
            fixState.mode = 'done';
            render();
            await applySongFixCompletion(fixState.song, pick, { action: 'replace' });
            return;
          }
          if (isActiveFixState(st)) {
            toast(W.manualQueuedToast, 'info', { track: fixState.song });
            fixState.status = {
              fixId: pick?.fixId || '',
              key: pick?.key || '',
              state: st,
              detail: pick?.detail || '',
            };
            fixState.mode = 'progress';
            render();
            if (pick?.fixId) {
              startFixPolling(pick.fixId, { action: 'replace' });
            } else {
              if (typeof resumeAcquisitions === 'function') resumeAcquisitions();
              if (typeof client?.getSongFixStatus === 'function') startFixPolling('', { action: 'replace' });
            }
            return;
          }
          fixState.manualError = pick?.detail || W.manualError;
          render();
        } catch (err) {
          if (!isAlive()) return;
          fixState.busyAction = '';
          fixState.manualError = err?.message || W.manualError;
          render();
        }
      };

      const handleFixSongResponse = async (res, { action = 'replace' } = {}) => {
        const outcome = classifyFixSongState(res?.state);
        if (outcome === 'done') {
          fixState.status = res;
          fixState.mode = 'done';
          render();
          await applySongFixCompletion(fixState.song, res, { action });
          return;
        }
        if (outcome === 'active') {
          fixState.status = res;
          fixState.mode = 'progress';
          render();
          startFixPolling(res?.fixId || '', { action });
          return;
        }
        if (outcome === 'requested') {
          fixState.status = res;
          fixState.mode = 'requested';
          render();
          return;
        }
        if (action === 'putBack') {
          fixState.errorBanner = res?.detail || W.failedDetail;
          render();
          return;
        }
        fixState.status = res || { state: 'failed', detail: W.failedDetail };
        fixState.mode = outcome === 'notFound' ? 'notFound' : 'failed';
        render();
      };

      const runPutBack = async () => {
        if (fixState.busyAction) return;
        fixState.busyAction = 'putBack';
        fixState.errorBanner = '';
        render();
        try {
          const res = await client.fixSong({ id: fixState.song.id, action: 'putBack' });
          if (!isAlive()) return;
          fixState.busyAction = '';
          await handleFixSongResponse(res, { action: 'putBack' });
        } catch (err) {
          if (!isAlive()) return;
          fixState.busyAction = '';
          fixState.errorBanner = err?.message || W.failedDetail;
          render();
        }
      };

      const runReplace = async () => {
        if (!fixState.selectedIssue || fixState.busyAction) return;
        fixState.busyAction = 'replace';
        fixState.errorBanner = '';
        render();
        try {
          const res = await client.fixSong({
            id: fixState.song.id,
            action: 'replace',
            issue: fixState.selectedIssue,
            mismatch: fixState.selectedIssue === 'wrongVersion' ? (fixState.selectedMismatch || undefined) : undefined,
          });
          if (!isAlive()) return;
          fixState.busyAction = '';
          await handleFixSongResponse(res, { action: 'replace' });
        } catch (err) {
          if (!isAlive()) return;
          fixState.busyAction = '';
          fixState.errorBanner = err?.message || W.failedDetail;
          render();
        }
      };

      const runRequestFix = async () => {
        if (!fixState.selectedIssue || fixState.busyAction) return;
        fixState.busyAction = 'requestFix';
        fixState.errorBanner = '';
        render();
        try {
          const res = await client.fixSong({
            id: fixState.song.id,
            action: 'requestFix',
            issue: fixState.selectedIssue,
            mismatch: fixState.selectedIssue === 'wrongVersion' ? (fixState.selectedMismatch || undefined) : undefined,
            note: fixState.requestNote.trim() || undefined,
          });
          if (!isAlive()) return;
          fixState.busyAction = '';
          const outcome = classifyFixSongState(res?.state);
          if (outcome !== 'requested' && outcome !== 'done' && outcome !== 'active') {
            fixState.errorBanner = res?.detail || W.failedDetail;
            render();
            return;
          }
          fixState.status = res;
          fixState.mode = 'requested';
          toast(W.requestSentToast, 'info', { track: fixState.song });
          render();
        } catch (err) {
          if (!isAlive()) return;
          fixState.busyAction = '';
          fixState.errorBanner = err?.message || W.failedDetail;
          render();
        }
      };

      const tagValueToPatch = (key, rawVal) => {
        const val = rawVal === null || rawVal === undefined ? '' : String(rawVal).trim();
        if (key === 'year' || key === 'track') {
          if (!val) return { [key]: undefined };
          const num = Number(val);
          return Number.isFinite(num) && num > 0 ? { [key]: num } : {};
        }
        if (key === 'disc') {
          if (!val) return { discNumber: undefined };
          const num = Number(val);
          return Number.isFinite(num) && num > 0 ? { discNumber: num } : {};
        }
        if (key === 'title' || key === 'artist' || key === 'album' || key === 'albumArtist' || key === 'genre') {
          return { [key]: val };
        }
        return {};
      };

      const applyTagPatch = (songId, patch) => {
        if (!patch || !Object.keys(patch).length) return;
        const sid = String(songId);
        if (String(fixState.song.id) === sid) {
          Object.assign(fixState.song, patch);
        }
        if (typeof engine?.updateTrackMetadata === 'function') {
          engine.updateTrackMetadata(sid, patch);
        }
        if (ui.stageTracks?.has?.(sid)) {
          ui.stageTracks.set(sid, { ...ui.stageTracks.get(sid), ...patch });
        }
        if (Array.isArray(ui.detailSongs)) {
          for (const row of ui.detailSongs) {
            if (row && String(row.id) === sid) Object.assign(row, patch);
          }
        }
        if (typeof clearViewCache === 'function') clearViewCache();
        const snap = typeof engine?.getSnapshot === 'function' ? engine.getSnapshot() : null;
        if (snap?.track && String(snap.track.id) === sid && typeof renderPlayerChrome === 'function') {
          renderPlayerChrome(snap);
        }
      };

      const applySuggestedTags = async () => {
        const suggest = fixState.metaSuggestions;
        if (!suggest || !Array.isArray(suggest.diffs) || !suggest.diffs.length || fixState.metaBusy) return;
        const songId = String(fixState.song.id);
        const diffs = suggest.diffs.slice();
        const retagParams = { id: songId, action: 'retag' };
        for (const d of diffs) {
          retagParams[d.key] = d.to;
        }
        fixState.metaBusy = 'retag';
        fixState.metaNotice = '';
        fixState.errorBanner = '';
        render();
        try {
          const retagRes = await client.libraryAction(retagParams);
          if (!isAlive()) return;
          fixState.metaBusy = '';
          const st = String(retagRes?.state || '').toLowerCase();
          if (st === 'applied' || st === 'done') {
            const appliedPatch = {};
            const prevMap = {};
            for (const d of diffs) {
              const nextRaw = retagRes?.after && Object.prototype.hasOwnProperty.call(retagRes.after, d.key)
                ? retagRes.after[d.key]
                : d.to;
              Object.assign(appliedPatch, tagValueToPatch(d.key, nextRaw));
              prevMap[d.key] = retagRes?.before && Object.prototype.hasOwnProperty.call(retagRes.before, d.key)
                ? retagRes.before[d.key]
                : d.from;
            }
            applyTagPatch(songId, appliedPatch);
            fixState.metaSuggestions = null;
            fixState.metaNotice = retagRes?.detail || W.metaTagsApplied;
            fixState.metaNoticeTone = 'ok';
            render();
            if (typeof toast === 'function') {
              toast(retagRes?.detail || W.metaTagsApplied, 'info', {
                track: { ...fixState.song },
                actionLabel: W.undoAction,
                onAction: async () => {
                  try {
                    const undoRes = await client.libraryAction({ id: songId, action: 'undo' });
                    const undoSt = String(undoRes?.state || '').toLowerCase();
                    if (undoSt === 'applied' || undoSt === 'done') {
                      const restoredPatch = {};
                      for (const d of diffs) {
                        const backRaw = undoRes?.after && Object.prototype.hasOwnProperty.call(undoRes.after, d.key)
                          ? undoRes.after[d.key]
                          : prevMap[d.key];
                        Object.assign(restoredPatch, tagValueToPatch(d.key, backRaw));
                      }
                      applyTagPatch(songId, restoredPatch);
                      if (isAlive()) {
                        fixState.metaNotice = undoRes?.detail || W.metaTagsUndone;
                        fixState.metaNoticeTone = 'ok';
                        render();
                      }
                      toast(undoRes?.detail || W.metaTagsUndone, 'info', { track: { ...fixState.song } });
                    } else {
                      toast(undoRes?.detail || W.metaTagsUndoFailed, 'error');
                    }
                  } catch (err) {
                    toast(err?.message || W.metaTagsUndoFailed, 'error');
                  }
                },
              });
            }
            return;
          }
          if (st === 'queued' || st === 'pending' || st === 'running' || st === 'dryrun' || st === 'rehearsed') {
            fixState.metaSuggestions = null;
            fixState.metaNotice = retagRes?.detail || W.metaTagsQueued;
            fixState.metaNoticeTone = 'info';
            render();
            return;
          }
          fixState.errorBanner = retagRes?.detail || W.metaTagsApplyFailed;
          render();
        } catch (err) {
          if (!isAlive()) return;
          fixState.metaBusy = '';
          fixState.errorBanner = err?.message || W.metaTagsApplyFailed;
          render();
        }
      };

      const runMetadataAction = async kind => {
        if (kind === 'lyrics') {
          await loadLyricsChoices();
          return;
        }
        if (kind === 'manage') {
          if (!canShowOpenInManage(fixState.options, Boolean(ui.supportsManage))) return;
          closeModal();
          if (isOverlayActive($('immersive-view'))) setImmersiveOpen(false);
          if (manage?.openInspector && manage?.buildSingleTarget) {
            manage.openInspector(manage.buildSingleTarget('song', fixState.song), 'tags');
          } else {
            navigateRoute({ name: 'songs' });
          }
          return;
        }
        if (fixState.metaBusy) return;
        fixState.metaBusy = kind;
        fixState.metaNotice = '';
        fixState.metaNoticeTone = 'ok';
        if (kind === 'lookup') fixState.metaSuggestions = null;
        fixState.errorBanner = '';
        render();
        try {
          if (kind === 'lookup') {
            const res = await client.libraryAction({ id: fixState.song.id, action: 'lookup' });
            if (!isAlive()) return;
            fixState.metaBusy = '';
            const st = String(res?.state || '').toLowerCase();
            if (st === 'found') {
              const baseline = res?.current && typeof res.current === 'object' ? res.current : fixState.song;
              const diffs = diffSuggestedTags(baseline, res?.suggested);
              if (!diffs.length) {
                fixState.metaSuggestions = null;
                fixState.metaNotice = W.metaTagsNoMatch;
                fixState.metaNoticeTone = 'info';
              } else {
                fixState.metaSuggestions = {
                  diffs,
                  source: String(res?.source || ''),
                  release: String(res?.release || ''),
                };
                fixState.metaNotice = '';
              }
            } else if (st === 'queued' || st === 'pending' || st === 'running' || st === 'dryrun' || st === 'rehearsed') {
              fixState.metaSuggestions = null;
              fixState.metaNotice = res?.detail || W.metaLookingUpTags;
              fixState.metaNoticeTone = 'info';
            } else {
              fixState.metaSuggestions = null;
              fixState.errorBanner = res?.detail || W.metaLookupFailed;
            }
            render();
          } else if (kind === 'cover') {
            const actionName = fixState.song.coverArt ? 'cover-swap' : 'cover';
            const res = await client.libraryAction({ id: fixState.song.id, action: actionName });
            if (!isAlive()) return;
            fixState.metaBusy = '';
            const st = String(res?.state || '').toLowerCase();
            if (st === 'applied' || st === 'done') {
              applyCoverArtFix(fixState.song);
              fixState.metaNotice = res?.detail || W.metaCoverUpdated;
              fixState.metaNoticeTone = 'ok';
              toast(W.metaCoverUpdated, 'info', { track: fixState.song });
            } else if (st === 'queued' || st === 'pending' || st === 'running' || st === 'dryrun' || st === 'rehearsed') {
              fixState.metaNotice = res?.detail || W.metaCoverQueued;
              fixState.metaNoticeTone = 'info';
            } else {
              fixState.errorBanner = res?.detail || W.metaCoverFailed;
            }
            render();
          }
        } catch (err) {
          if (!isAlive()) return;
          fixState.metaBusy = '';
          fixState.errorBanner = err?.message || (kind === 'cover' ? W.metaCoverFailed : W.metaLookupFailed);
          render();
        }
      };

      const loadOptions = async () => {
        fixState.mode = 'loading';
        fixState.errorBanner = '';
        fixState.connBanner = '';
        render();
        if (typeof navigator !== 'undefined' && navigator.onLine === false) {
          fixState.mode = 'offline';
          render();
          return;
        }
        if (!ui.supportsSongFix && ui.supportsStreamVersions && (typeof isExternalLive === 'function' ? isExternalLive(fixState.song) : isExternalItem(fixState.song))) {
          fixState.options = { id: fixState.song.id, origin: 'stream', canPickStreamVersion: true, canReplace: false, canRequestFix: false, canOpenManage: false };
          fixState.mode = 'stream';
          await loadStreamVersions();
          return;
        }
        if (!ui.supportsSongFix && !ui.supportsStreamVersions) {
          fixState.mode = 'unsupported';
          render();
          return;
        }
        try {
          const opts = await client.getSongFixOptions(fixState.song.id);
          if (!isAlive()) return;
          fixState.options = opts || {};
          if (opts?.origin === 'stream' || (opts?.canPickStreamVersion && !opts?.canReplace && !opts?.canRequestFix)) {
            fixState.mode = 'stream';
            await loadStreamVersions();
            return;
          }
          if (opts?.activeFix && isActiveFixState(opts.activeFix.state)) {
            fixState.status = opts.activeFix;
            fixState.mode = 'progress';
            render();
            startFixPolling(opts.activeFix.fixId || '');
            return;
          }
          fixState.mode = 'choose';
          render();
        } catch (err) {
          if (!isAlive()) return;
          fixState.mode = 'loadError';
          fixState.errorBanner = err?.message || W.loadOptionsError;
          render();
        }
      };

      const onMount = (body, sessionId) => {
        fixState.sessionId = sessionId;
        body.onclick = ev => {
          const issueBtn = ev.target.closest?.('[data-fix-issue]');
          if (issueBtn) {
            fixState.selectedIssue = issueBtn.dataset.fixIssue || '';
            fixState.errorBanner = '';
            if (fixState.selectedIssue !== 'wrongVersion') fixState.selectedMismatch = '';
            render();
            return;
          }
          const mismatchBtn = ev.target.closest?.('[data-fix-mismatch]');
          if (mismatchBtn) {
            const val = mismatchBtn.dataset.fixMismatch || '';
            fixState.selectedMismatch = fixState.selectedMismatch === val ? '' : val;
            render();
            return;
          }
          if (ev.target.closest?.('[data-fix-put-back]')) {
            runPutBack();
            return;
          }
          if (ev.target.closest?.('[data-fix-submit]')) {
            runReplace();
            return;
          }
          if (ev.target.closest?.('[data-fix-request-submit]')) {
            runRequestFix();
            return;
          }
          if (ev.target.closest?.('[data-fix-manual]')) {
            startManualPick();
            return;
          }
          if (ev.target.closest?.('[data-fix-retry-options]')) {
            loadOptions();
            return;
          }
          const metaBtn = ev.target.closest?.('[data-fix-meta]');
          if (metaBtn) {
            runMetadataAction(metaBtn.dataset.fixMeta || '');
            return;
          }
          if (ev.target.closest?.('[data-fix-apply-tags]')) {
            applySuggestedTags();
            return;
          }
          const backBtn = ev.target.closest?.('[data-fix-back]');
          if (backBtn) {
            clearTimers();
            fixState.mode = backBtn.dataset.fixBack || 'choose';
            render();
            return;
          }
          const streamBtn = ev.target.closest?.('[data-fix-stream-video]');
          if (streamBtn) {
            pickStreamVersion(streamBtn.dataset.fixStreamVideo || '');
            return;
          }
          if (ev.target.closest?.('[data-fix-stream-reset]')) {
            pickStreamVersion('auto');
            return;
          }
          const lyricsBtn = ev.target.closest?.('[data-fix-lyrics-choice]');
          if (lyricsBtn) {
            pickLyricsChoice(lyricsBtn.dataset.fixLyricsChoice || '');
            return;
          }
          const manualPickBtn = ev.target.closest?.('[data-fix-manual-pick]');
          if (manualPickBtn) {
            submitManualPick(Number(manualPickBtn.dataset.fixManualPick), manualPickBtn.dataset.fixManualCopy || '', false);
            return;
          }
          if (ev.target.closest?.('[data-fix-manual-confirm]') && fixState.manualConfirm) {
            const { index, copy } = fixState.manualConfirm;
            submitManualPick(index, copy, true);
          }
        };
        loadOptions();
      };

      const sid = openModal(W.modalTitle, buildModalHtml(), onMount, {
        cardClass: 'modal-fix',
        onClose: () => {
          fixState.closed = true;
          clearTimers();
        },
        returnFocusTo: trigger,
      });
      return { sessionId: sid, state: fixState };
    }

    function openSettingsModal(initialTab = 'playback') {
      setAccountMenuOpen(false);
      if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
      if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
      if (typeof closeTrackMenu === 'function') closeTrackMenu();
      if (isOverlayActive($('modal-backdrop'))) closeModal();
      if (!prefs) {
        openSignalPathModal();
        return;
      }
      const tab = SETTINGS_TABS.includes(initialTab) ? initialTab : 'playback';
      navigateRoute({ name: 'settings', tab });
    }

    function showSettings(initialTab = 'playback', { updateHash = true } = {}) {
      if (!prefs) {
        openSignalPathModal();
        return;
      }
      setAccountMenuOpen(false);
      if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
      if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
      if (typeof closeTrackMenu === 'function') closeTrackMenu();
      if (isOverlayActive($('modal-backdrop'))) closeModal();
      if (isOverlayActive($('immersive-view'))) setImmersiveOpen(false);
      if (isOverlayActive($('queue-drawer-backdrop'))) toggleQueueDrawer(false);
      const isEntering = ui.view !== 'settings';
      let activeTab = SETTINGS_TABS.includes(initialTab) ? initialTab : 'playback';
      ++ui.viewNonce;
      if (typeof beginViewLoad === 'function') beginViewLoad();
      ui.view = 'settings';
      setNavActive('settings');
      if (updateHash) pushHash(`#/settings/${activeTab}`);

      const tabs = [
        { key: 'playback', label: 'Playback & Audio', icon: 'pi-volume' },
        { key: 'eq', label: 'Equalizer & Sound', icon: 'pi-sliders' },
        { key: 'appearance', label: 'Appearance', icon: 'pi-moon' },
        { key: 'lyrics', label: 'Lyrics & Stage', icon: 'pi-lyrics' },
        { key: 'apps', label: 'Octo Apps', icon: 'pi-device' },
        { key: 'scrobbling', label: 'Scrobbling', icon: 'pi-send' },
        { key: 'shortcuts', label: 'Shortcuts & Account', icon: 'pi-keyboard' },
      ];

      function renderTabContent(tabKey) {
        const u = prefs.getUser();
        const d = prefs.getDevice();
        const snap = engine.getSnapshot();
        const curQ = client.getQuality().key;
        const canSink = Boolean($('audio-el') && typeof $('audio-el').setSinkId === 'function' && navigator.mediaDevices?.enumerateDevices);
        if (tabKey === 'scrobbling' && root.OctoScrobbleLinks) return root.OctoScrobbleLinks.render();

        if (tabKey === 'playback') {
          const capKbps = Number(ui.userProfile?.maxBitRate || 0);
          return `
            <div class="settings-group">
              <div class="settings-group-title">Streaming &amp; Queue</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Streaming quality</div>
                    <div class="settings-note">${capKbps > 0 ? `Server account cap: ${esc(capKbps)} kbps` : 'Original streams unmodified files when your browser supports them'}</div>
                  </div>
                  <select class="settings-select" data-set-quality="1">
                    ${root.OctoSubsonic.QUALITY_PRESETS.map(q => `<option value="${esc(q.key)}"${q.key === curQ ? ' selected' : ''}>${esc(q.label)}</option>`).join('')}
                  </select>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">When clicking a track</div>
                    <div class="settings-note">Choose how clicking a row in an album or playlist updates your queue</div>
                  </div>
                  <select class="settings-select" data-user-select="defaultTrackClick">
                    <option value="playQueue"${u.defaultTrackClick === 'playQueue' ? ' selected' : ''}>Play &amp; queue list</option>
                    <option value="playKeep"${u.defaultTrackClick === 'playKeep' ? ' selected' : ''}>Play now, keep queue</option>
                    <option value="playNext"${u.defaultTrackClick === 'playNext' ? ' selected' : ''}>Play next</option>
                    <option value="enqueue"${u.defaultTrackClick === 'enqueue' ? ' selected' : ''}>Add to end</option>
                  </select>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Endless Auto-Radio</div>
                    <div class="settings-note">Automatically queue similar tracks when your queue ends</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="autoRadio"${u.autoRadio ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                ${(() => {
                  const mix = root.OctoRadioMix;
                  const pct = mix ? mix.clampDiscoveryPercent(u.radioDiscoveryPercent ?? 50) : 50;
                  const ratioText = mix ? mix.discoveryRatioCopy(pct) : '';
                  const modes = mix ? mix.RADIO_DISCOVERY_MODES : [];
                  const conflict = mix ? mix.settingsDiscoveryConflict(pct, snap.radioSession) : null;
                  return `
                <div class="settings-row settings-row-stack">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Radio discovery</div>
                    <div class="settings-note radio-ratio-copy" data-radio-ratio-copy="1">${esc(ratioText)}</div>
                  </div>
                  <div class="settings-slider-row">
                    <input type="range" class="range-bar" min="0" max="100" step="5" value="${pct}" data-discovery-range="1" style="--range-pct:${pct}%" aria-label="Radio discovery percentage" />
                    <span class="settings-slider-val" data-val-for="radioDiscoveryPercent">${pct}%</span>
                  </div>
                  <div class="radio-mode-pills" role="group" aria-label="Radio discovery presets">
                    ${modes.map(m => `<button type="button" class="radio-mode-pill${m.percent === pct ? ' active' : ''}" data-radio-mode="${m.percent}" aria-pressed="${m.percent === pct}">${esc(m.label)} ${m.percent}%</button>`).join('')}
                  </div>
                  <div class="radio-conflict-banner" data-radio-conflict="1"${conflict ? '' : ' hidden'}>
                    <span data-radio-conflict-msg="1">${esc(conflict ? conflict.message : '')}</span>
                    <button type="button" class="btn btn-ghost btn-sm" data-apply-radio-default="1">Apply now</button>
                  </div>
                </div>`;
                })()}
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Resume queue on reload</div>
                    <div class="settings-note">Restore your last synced OpenSubsonic queue and position on startup</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="resumeOnReload"${u.resumeOnReload ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
              </div>
            </div>
            ${ui.supportsConnect ? connectUi.settingsHtml() : ''}

            <div class="settings-group">
              <div class="settings-group-title">Transitions &amp; Loudness</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Gapless playback</div>
                    <div class="settings-note">Pre-buffer the next track on a second deck for seamless transitions</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="gapless"${u.gapless ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row settings-row-stack">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Equal-power crossfade</div>
                    <div class="settings-note">Smoothly blend between tracks using a constant-power cosine/sine curve</div>
                  </div>
                  <div class="settings-slider-row">
                    <input type="range" class="range-bar" min="0" max="12" step="1" value="${esc(u.crossfadeSec)}" data-user-range="crossfadeSec" style="--range-pct:${(u.crossfadeSec / 12) * 100}%" />
                    <span class="settings-slider-val" data-val-for="crossfadeSec">${u.crossfadeSec > 0 ? `${u.crossfadeSec}s` : 'Off'}</span>
                  </div>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Smart Album Gapless</div>
                    <div class="settings-note">Automatically bypass crossfade between consecutive tracks of the same album</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="albumGapless"${u.albumGapless ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">ReplayGain loudness normalization</div>
                    <div class="settings-note">Smart uses Album Gain for consecutive album tracks and Track Gain for playlists</div>
                  </div>
                  <select class="settings-select" data-user-select="replayGainMode">
                    <option value="off"${u.replayGainMode === 'off' ? ' selected' : ''}>Off (Bit-Perfect)</option>
                    <option value="smart"${u.replayGainMode === 'smart' ? ' selected' : ''}>Smart (Auto)</option>
                    <option value="track"${u.replayGainMode === 'track' ? ' selected' : ''}>Track</option>
                    <option value="album"${u.replayGainMode === 'album' ? ' selected' : ''}>Album</option>
                  </select>
                </div>
              </div>
            </div>

            <div class="settings-group">
              <div class="settings-group-title">Sleep Timer, Speed &amp; Scrobbling</div>
              <div class="settings-card">
                ${snap.remote ? `
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Sleep timer on ${esc(snap.deviceName || 'the other device')}</div>
                    <div class="settings-note">${snap.sleepMode && snap.sleepMode !== 'off'
                      ? `${esc(formatSleepBadge(snap))} left`
                      : 'Set a sleep timer on the device that is playing.'}</div>
                  </div>
                  ${snap.sleepMode && snap.sleepMode !== 'off' ? '<button type="button" class="btn btn-sm" data-sleep-cancel-remote="1">Cancel</button>' : ''}
                </div>
                <div class="settings-note settings-note-row">Speed and sound settings below apply on this browser only.</div>` : `
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Sleep timer</div>
                    <div class="settings-note">Gently fades audio out over 10 seconds before pausing</div>
                  </div>
                  <select class="settings-select" data-sleep-select="1">
                    <option value="off"${snap.sleepMode === 'off' ? ' selected' : ''}>Off</option>
                    <option value="15m"${snap.sleepMode === '15m' ? ' selected' : ''}>15 minutes</option>
                    <option value="30m"${snap.sleepMode === '30m' ? ' selected' : ''}>30 minutes</option>
                    <option value="45m"${snap.sleepMode === '45m' ? ' selected' : ''}>45 minutes</option>
                    <option value="60m"${snap.sleepMode === '60m' ? ' selected' : ''}>60 minutes</option>
                    <option value="endOfTrack"${snap.sleepMode === 'endOfTrack' ? ' selected' : ''}>End of track</option>
                    <option value="endOfAlbum"${snap.sleepMode === 'endOfAlbum' ? ' selected' : ''}>End of album</option>
                  </select>
                </div>`}
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Playback speed</div>
                    <div class="settings-note">Preserves musical pitch across all speeds</div>
                  </div>
                  <select class="settings-select" data-rate-select="1">
                    ${[0.75, 1, 1.25, 1.5, 1.75, 2].map(r => `<option value="${r}"${Math.abs((u.playbackRate || 1) - r) < 0.01 ? ' selected' : ''}>${r}x</option>`).join('')}
                  </select>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Scrobble plays</div>
                    <div class="settings-note">Report Now Playing and completed listens (after 50% or 4 min) to your server</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="scrobbleEnabled"${u.scrobbleEnabled ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
              </div>
            </div>

            <details class="settings-disclosure">
              <summary>Advanced ReplayGain &amp; Output Device</summary>
              <div class="settings-row settings-row-stack">
                <div class="settings-label-wrap">
                  <div class="settings-label">ReplayGain preamp (tagged tracks)</div>
                  <div class="settings-note">Extra gain offset applied to tracks with ReplayGain tags</div>
                </div>
                <div class="settings-slider-row">
                  <input type="range" class="range-bar" min="-6" max="6" step="0.5" value="${esc(u.rgTaggedPreampDb)}" data-user-range="rgTaggedPreampDb" style="--range-pct:${((u.rgTaggedPreampDb + 6) / 12) * 100}%" />
                  <span class="settings-slider-val" data-val-for="rgTaggedPreampDb">${u.rgTaggedPreampDb > 0 ? '+' : ''}${u.rgTaggedPreampDb} dB</span>
                </div>
              </div>
              <div class="settings-row settings-row-stack">
                <div class="settings-label-wrap">
                  <div class="settings-label">Fallback gain (untagged tracks)</div>
                  <div class="settings-note">Keeps loud untagged files from jumping above ReplayGain tracks</div>
                </div>
                <div class="settings-slider-row">
                  <input type="range" class="range-bar" min="-12" max="0" step="0.5" value="${esc(u.rgUntaggedPreampDb)}" data-user-range="rgUntaggedPreampDb" style="--range-pct:${((u.rgUntaggedPreampDb + 12) / 12) * 100}%" />
                  <span class="settings-slider-val" data-val-for="rgUntaggedPreampDb">${u.rgUntaggedPreampDb} dB</span>
                </div>
              </div>
              <div class="settings-row">
                <div class="settings-label-wrap">
                  <div class="settings-label">Prevent peak clipping</div>
                  <div class="settings-note">Cap positive ReplayGain boosts using each track's peak tag</div>
                </div>
                <label class="switch"><input type="checkbox" data-user-toggle="rgPreventClipping"${u.rgPreventClipping ? ' checked' : ''} /><span class="switch-track"></span></label>
              </div>
              ${canSink ? `
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Audio output device</div>
                    <div class="settings-note">Route Afterglow playback to a specific speaker or DAC</div>
                  </div>
                  <select class="settings-select" id="settings-sink-select">
                    <option value="default">System Default</option>
                  </select>
                </div>` : ''}
            </details>`;
        }

        if (tabKey === 'eq') {
          const bands = root.OctoPlayerDsp?.EQ_BANDS || [];
          const presetNames = Object.keys(root.OctoPlayerDsp?.EQ_PRESETS || { Flat: [] });
          const bal = Number(u.balance) || 0;
          const balLabel = Math.abs(bal) < 0.02 ? 'Center' : `${bal > 0 ? 'R' : 'L'} ${Math.round(Math.abs(bal) * 100)}%`;
          return `
            <div class="settings-group">
              <div class="settings-group-title">10-Band ISO Equalizer</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Enable Equalizer</div>
                    <div class="settings-note">Applies automatic headroom compensation and a -0.5 dBFS peak limiter</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="eqEnabled"${u.eqEnabled ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="eq-presets">
                  ${presetNames.map(name => `<button type="button" class="pill${u.eqPreset === name ? ' active' : ''}" data-eq-preset="${esc(name)}">${esc(name)}</button>`).join('')}
                  <button type="button" class="btn btn-ghost btn-sm eq-reset-btn" data-eq-reset="1">Reset Flat</button>
                </div>
                <div class="eq-grid${u.eqEnabled ? '' : ' is-disabled'}" id="settings-eq-grid">
                  ${bands.map((b, i) => {
                    const val = Number(u.eqBands?.[i]) || 0;
                    return `
                      <div class="eq-col">
                        <span class="eq-val" data-eq-val="${i}">${val > 0 ? `+${val}` : val}</span>
                        <div class="eq-slider-slot">
                          <input type="range" class="eq-slider" min="-12" max="12" step="0.5" value="${val}" data-eq-band="${i}" aria-label="${esc(b.label)} Hz band" />
                        </div>
                        <span class="eq-freq">${esc(b.label)}</span>
                      </div>`;
                  }).join('')}
                </div>
              </div>
            </div>

            <div class="settings-group">
              <div class="settings-group-title">Channel Routing</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Mono downmix</div>
                    <div class="settings-note">Combine left and right channels for single-earbud listening</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="mono"${u.mono ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row settings-row-stack">
                  <div style="display:flex;align-items:center;justify-content:space-between;gap:8px">
                    <div class="settings-label">Stereo balance</div>
                    <button type="button" class="shelf-link" data-reset-balance="1"${Math.abs(bal) < 0.02 ? ' disabled' : ''}>Reset</button>
                  </div>
                  <div class="settings-slider-row">
                    <input type="range" class="range-bar" min="-1" max="1" step="0.05" value="${bal}" data-user-range="balance" style="--range-pct:${((bal + 1) / 2) * 100}%" />
                    <span class="settings-slider-val" data-val-for="balance">${esc(balLabel)}</span>
                  </div>
                </div>
              </div>
            </div>`;
        }

        if (tabKey === 'appearance') {
          const themes = [
            { key: 'dark', label: 'Obsidian', sw: 'sw-dark' },
            { key: 'oled', label: 'OLED Black', sw: 'sw-oled' },
            { key: 'daylight', label: 'Daylight', sw: 'sw-daylight' },
            { key: 'system', label: 'System', sw: 'sw-system' },
          ];
          return `
            <div class="settings-group">
              <div class="settings-group-title">Theme</div>
              <div class="settings-card">
                <div class="theme-grid">
                  ${themes.map(t => `
                    <button type="button" class="theme-tile${d.theme === t.key ? ' active' : ''}" data-device-theme="${esc(t.key)}">
                      <span class="theme-swatch ${t.sw}" aria-hidden="true"></span>
                      <span>${esc(t.label)}</span>
                    </button>`).join('')}
                </div>
              </div>
            </div>

            <div class="settings-group">
              <div class="settings-group-title">Surface &amp; Density</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Dynamic artwork glow</div>
                    <div class="settings-note">Blend subtle ambient colors from the active album cover behind the stage</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-device-toggle="dynamicGlow"${d.dynamicGlow ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Layout density</div>
                    <div class="settings-note">Compact fits more albums and tracks on screen at once</div>
                  </div>
                  <select class="settings-select" data-device-select="density">
                    <option value="comfortable"${d.density === 'comfortable' ? ' selected' : ''}>Comfortable</option>
                    <option value="compact"${d.density === 'compact' ? ' selected' : ''}>Compact</option>
                  </select>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Show audio format badges</div>
                    <div class="settings-note">Display codec, bit depth, and sample rate chips on album headers</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-device-toggle="showFormatBadges"${d.showFormatBadges ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Motion &amp; transitions</div>
                    <div class="settings-note">Respect your OS preference or disable animations explicitly</div>
                  </div>
                  <select class="settings-select" data-device-select="motionMode">
                    <option value="system"${d.motionMode === 'system' ? ' selected' : ''}>Follow OS</option>
                    <option value="reduced"${d.motionMode === 'reduced' ? ' selected' : ''}>Reduced</option>
                    <option value="full"${d.motionMode === 'full' ? ' selected' : ''}>Full</option>
                  </select>
                </div>
              </div>
            </div>`;
        }

        if (tabKey === 'lyrics') {
          return `
            <div class="settings-group">
              <div class="settings-group-title">Full-Screen Stage &amp; Lyrics</div>
              <div class="settings-card">
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Auto-scroll synced lyrics</div>
                    <div class="settings-note">Keep the current lyric line centered as the track progresses</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="lyricsAutoScroll"${u.lyricsAutoScroll ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Click lyric line to seek</div>
                    <div class="settings-note">Jump playback directly to any timestamped lyric line</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-user-toggle="lyricsClickToSeek"${u.lyricsClickToSeek ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Lyrics text size</div>
                    <div class="settings-note">Adjust readability for desktop or couch viewing</div>
                  </div>
                  <select class="settings-select" data-device-select="lyricsSize">
                    <option value="s"${d.lyricsSize === 's' ? ' selected' : ''}>Small</option>
                    <option value="m"${d.lyricsSize === 'm' ? ' selected' : ''}>Medium</option>
                    <option value="l"${d.lyricsSize === 'l' ? ' selected' : ''}>Large</option>
                  </select>
                </div>
                <div class="settings-row">
                  <div class="settings-label-wrap">
                    <div class="settings-label">Signal Path indicator dot</div>
                    <div class="settings-note">Show live Lossless, Enhanced, or Transcode status beside the quality pill</div>
                  </div>
                  <label class="switch"><input type="checkbox" data-device-toggle="showSignalPath"${d.showSignalPath ? ' checked' : ''} /><span class="switch-track"></span></label>
                </div>
              </div>
            </div>`;
        }

        if (tabKey === 'apps') {
          return `
            <div class="settings-group">
              <div class="apps-showcase-hero">
                <div class="apps-showcase-kicker">Native Octo Apps</div>
                <h2 class="apps-showcase-title">Enhance your listening with the Octo apps</h2>
                <p class="apps-showcase-sub">The web player is great for quick listening anywhere. When you want offline downloads, a dedicated Rust audio engine, gapless playback, global media keys, and synced queues, Octo's native apps take it further.</p>
              </div>
              <div class="apps-showcase-grid">
                <article class="apps-showcase-card">
                  <div class="apps-showcase-card-head">
                    <div class="apps-showcase-name">Octo for iPhone</div>
                    <span class="apps-showcase-badge">iOS 26+ · TestFlight</span>
                  </div>
                  <ul class="apps-feature-list">
                    <li>Offline downloads</li>
                    <li>AirPlay, Siri &amp; Shortcuts</li>
                    <li>Lock screen &amp; widgets</li>
                    <li>Automatic updates via TestFlight</li>
                  </ul>
                  <div class="apps-card-actions">
                    <a class="btn btn-primary" href="${esc(OCTO_APP_URLS.iphone)}" target="_blank" rel="noopener noreferrer">Join the beta</a>
                  </div>
                </article>
                <article class="apps-showcase-card">
                  <div class="apps-showcase-card-head">
                    <div class="apps-showcase-name">Octo for Desktop</div>
                    <span class="apps-showcase-badge">Windows · macOS · Linux</span>
                  </div>
                  <ul class="apps-feature-list">
                    <li>Custom Rust audio engine</li>
                    <li>Ctrl+K command palette</li>
                    <li>Mini player &amp; media keys</li>
                    <li>Synced queues &amp; live lists</li>
                  </ul>
                  <div class="apps-card-actions">
                    <a class="btn btn-primary" href="${esc(OCTO_APP_URLS.releases)}" target="_blank" rel="noopener noreferrer">Download Desktop App</a>
                    <a class="btn btn-ghost" href="${esc(OCTO_APP_URLS.source)}" target="_blank" rel="noopener noreferrer">Source on GitHub</a>
                  </div>
                </article>
                <article class="apps-showcase-card">
                  <div class="apps-showcase-card-head">
                    <div class="apps-showcase-name">Octo for Android</div>
                    <span class="apps-showcase-badge">Android 10+ · F-Droid</span>
                  </div>
                  <ul class="apps-feature-list">
                    <li>Offline downloads</li>
                    <li>Wi-Fi &amp; mobile quality profiles</li>
                    <li>Lock screen &amp; widgets</li>
                    <li>Automatic updates via F-Droid</li>
                  </ul>
                  <div class="apps-card-actions">
                    <a class="btn btn-primary" href="${esc(OCTO_APP_URLS.fdroid)}" target="_blank" rel="noopener noreferrer">Get on F-Droid</a>
                    <a class="btn btn-ghost" href="${esc(OCTO_APP_URLS.releases)}" target="_blank" rel="noopener noreferrer">Direct APK</a>
                  </div>
                </article>
              </div>
            </div>`;
        }

        const userName = client.getSession()?.username || 'Listener';
        const prof = ui.userProfile;
        const chips = [];
        if (prof) {
          chips.push(`<span class="role-chip${prof.adminRole ? '' : ' muted'}">${prof.adminRole ? 'Admin' : 'Listener'}</span>`);
          chips.push(`<span class="role-chip${prof.shareRole !== false ? '' : ' muted'}">${prof.shareRole !== false ? 'Can Share' : 'No Shares'}</span>`);
          chips.push(`<span class="role-chip${prof.downloadRole !== false ? '' : ' muted'}">${prof.downloadRole !== false ? 'Can Download' : 'Stream Only'}</span>`);
          if (Number(prof.maxBitRate) > 0) {
            chips.push(`<span class="role-chip muted">Cap ${esc(prof.maxBitRate)} kbps</span>`);
          }
        }
        return `
          <div class="settings-group">
            <div class="settings-group-title">Input &amp; Hardware Controls</div>
            <div class="settings-card">
              <div class="settings-row">
                <div class="settings-label-wrap">
                  <div class="settings-label">Single-key keyboard shortcuts</div>
                  <div class="settings-note">Disable if you use voice dictation or screen-reader navigation</div>
                </div>
                <label class="switch"><input type="checkbox" data-device-toggle="singleKeyShortcuts"${d.singleKeyShortcuts ? ' checked' : ''} /><span class="switch-track"></span></label>
              </div>
              <div class="settings-row">
                <div class="settings-label-wrap">
                  <div class="settings-label">OS media keys &amp; lock-screen controls</div>
                  <div class="settings-note">Publish track title, cover art, and transport actions to your device</div>
                </div>
                <label class="switch"><input type="checkbox" data-device-toggle="mediaSessionEnabled"${d.mediaSessionEnabled ? ' checked' : ''} /><span class="switch-track"></span></label>
              </div>
              <div class="settings-row">
                <div class="settings-label-wrap">
                  <div class="settings-label">Keyboard cheat sheet</div>
                  <div class="settings-note">View every playback, queue, and navigation shortcut</div>
                </div>
                <button type="button" class="btn btn-ghost btn-sm" id="settings-open-shortcuts">View shortcuts (?)</button>
              </div>
            </div>
          </div>

          <div class="settings-group">
            <div class="settings-group-title">Keyboard Shortcuts</div>
            <div class="settings-card settings-shortcuts-card">
              <div class="shortcut-grid">
                ${KEYBOARD_SHORTCUTS.map(([k, desc]) => `
                  <div class="shortcut-row">
                    <span>${esc(desc)}</span>
                    <span class="kbd-chip">${esc(k)}</span>
                  </div>`).join('')}
              </div>
            </div>
          </div>

          <div class="settings-group">
            <div class="settings-group-title">Signed-in Account</div>
            <div class="settings-card">
              <div class="settings-row">
                <div class="settings-label-wrap">
                  <div class="settings-label">${esc(userName)}</div>
                  <div class="settings-note">Listening preferences are stored per account; theme and output stay per device.</div>
                  ${chips.length ? `<div class="role-chips">${chips.join('')}</div>` : ''}
                </div>
                <a class="btn btn-ghost btn-sm" href="#/account">Change password</a>
                <button type="button" class="btn btn-ghost btn-sm" id="settings-reset-device">Reset device</button>
              </div>
            </div>
          </div>`;
      }

      async function hydrateOutputDevices(paneEl) {
        connectUi.bindSettings(paneEl);
        const sel = paneEl?.querySelector('#settings-sink-select');
        if (!sel || !navigator.mediaDevices?.enumerateDevices) return;
        try {
          const devices = await navigator.mediaDevices.enumerateDevices();
          const outputs = devices.filter(dev => dev.kind === 'audiooutput');
          const curSink = prefs.getDevice().sinkId || 'default';
          if (!outputs.length) return;
          sel.innerHTML = outputs.map((dev, idx) => {
            const id = dev.deviceId || 'default';
            const label = dev.label || (id === 'default' ? 'System Default' : `Audio Output ${idx + 1}`);
            return `<option value="${esc(id)}"${id === curSink ? ' selected' : ''}>${esc(label)}</option>`;
          }).join('');
        } catch {}
      }

      const stage = $('main-stage');
      stage.innerHTML = `
        <header class="page-head settings-page-head">
          <h1>Settings</h1>
          <p class="settings-page-sub">Tune playback, sound, appearance, and connect Octo's native apps.</p>
        </header>
        <div class="settings-page-shell" id="settings-page-root">
          <label class="settings-page-select"><span class="sr-only">Settings section</span><select class="sort-select" data-settings-select>${tabs.map(t => `<option value="${t.key}"${t.key === activeTab ? ' selected' : ''}>${esc(t.label)}</option>`).join('')}</select></label>
          <nav class="settings-page-nav glaze frosted" role="tablist" aria-label="Settings categories">
            ${tabs.map(t => `<button type="button" class="settings-tab${t.key === activeTab ? ' active' : ''}" data-settings-tab="${t.key}" role="tab" aria-selected="${t.key === activeTab}"><svg class="ic" aria-hidden="true"><use href="#${t.icon}"/></svg><span>${esc(t.label)}</span></button>`).join('')}
          </nav>
          <div class="settings-page-content settings-pane" id="settings-pane">${renderTabContent(activeTab)}</div>
        </div>`;

      if (isEntering) animateStage();

      const rootEl = stage.querySelector('#settings-page-root');
      const pane = rootEl?.querySelector('#settings-pane');
      if (activeTab === 'playback') hydrateOutputDevices(pane);
      if (activeTab === 'scrobbling') mountScrobbleLinks(pane);

      function mountScrobbleLinks(paneEl) {
        root.OctoScrobbleLinks?.mount(paneEl, {
          client,
          toast: (message, kind) => toast(message, kind, { showArt: false }),
          owner: ui.userProfile?.adminRole === true,
          adminHref,
        });
      }

      let discoveryKeyTimer = null;
      let isKeyStepping = false;
      function syncSettingsDiscoveryConflict(val) {
        const mix = root.OctoRadioMix;
        const conflictEl = rootEl?.querySelector('[data-radio-conflict]');
        const msgEl = rootEl?.querySelector('[data-radio-conflict-msg]');
        if (conflictEl && msgEl && mix) {
          const conflict = mix.settingsDiscoveryConflict(val, engine.getSnapshot().radioSession);
          conflictEl.hidden = !conflict;
          msgEl.textContent = conflict ? conflict.message : '';
        }
      }
      function commitDiscoveryDefault(pct) {
        clearTimeout(discoveryKeyTimer);
        discoveryKeyTimer = null;
        isKeyStepping = false;
        const mix = root.OctoRadioMix;
        const clamped = mix ? mix.snapDiscoveryPercent(pct) : Number(pct);
        prefs.setUser({ radioDiscoveryPercent: clamped });
        syncSettingsDiscoveryConflict(clamped);
      }

      function selectTab(nextTab) {
        if (!SETTINGS_TABS.includes(nextTab)) return;
        activeTab = nextTab;
        rootEl.querySelectorAll('[data-settings-tab]').forEach(b => {
          const on = b.dataset.settingsTab === nextTab;
          b.classList.toggle('active', on);
          b.setAttribute('aria-selected', String(on));
        });
        const select = rootEl.querySelector('[data-settings-select]');
        if (select) select.value = nextTab;
        pushHash(`#/settings/${activeTab}`);
        pane.innerHTML = renderTabContent(activeTab);
        animatePanelIn(pane);
        if (activeTab === 'playback') hydrateOutputDevices(pane);
        if (activeTab === 'scrobbling') mountScrobbleLinks(pane);
      }

      rootEl?.addEventListener('click', ev => {
        const cancelRemoteSleep = ev.target.closest('[data-sleep-cancel-remote]');
        if (cancelRemoteSleep) {
          cancelRemoteSleep.disabled = true;
          const name = connectUi.deviceName(remote.targetId());
          Promise.resolve(engine.setSleepTimer('off')).then(result => {
            if (result?.ok) {
              toast(`Sleep timer cancelled on ${name}.`);
              cancelRemoteSleep.closest('.settings-row')?.querySelector('.settings-note')?.replaceChildren('Set a sleep timer on the device that is playing.');
              cancelRemoteSleep.remove();
            } else {
              cancelRemoteSleep.disabled = false;
            }
          });
          return;
        }
        const tabBtn = ev.target.closest('[data-settings-tab]');
        if (tabBtn) {
          selectTab(tabBtn.dataset.settingsTab);
          return;
        }
        const themeBtn = ev.target.closest('[data-device-theme]');
        if (themeBtn) {
          prefs.setDevice({ theme: themeBtn.dataset.deviceTheme });
          rootEl.querySelectorAll('[data-device-theme]').forEach(b => b.classList.toggle('active', b === themeBtn));
          return;
        }
        const presetBtn = ev.target.closest('[data-eq-preset]');
        if (presetBtn && root.OctoPlayerDsp) {
          const name = presetBtn.dataset.eqPreset;
          const bands = root.OctoPlayerDsp.EQ_PRESETS[name];
          if (bands) {
            prefs.setUser({ eqEnabled: true, eqPreset: name, eqBands: bands.slice() });
            pane.innerHTML = renderTabContent('eq');
          }
          return;
        }
        if (ev.target.closest('[data-eq-reset]') && root.OctoPlayerDsp) {
          prefs.setUser({ eqPreset: 'Flat', eqBands: root.OctoPlayerDsp.EQ_PRESETS.Flat.slice() });
          pane.innerHTML = renderTabContent('eq');
          return;
        }
        const modeBtn = ev.target.closest('[data-radio-mode]');
        if (modeBtn) {
          const pct = Number(modeBtn.dataset.radioMode);
          commitDiscoveryDefault(pct);
          pane.innerHTML = renderTabContent('playback');
          hydrateOutputDevices(pane);
          return;
        }
        if (ev.target.closest('[data-apply-radio-default]')) {
          engine.applyGlobalRadioDefaultNow().then(res => {
            if (res?.notice) toast(res.notice);
            if (activeTab === 'playback' && pane && pane.isConnected) {
              pane.innerHTML = renderTabContent('playback');
              hydrateOutputDevices(pane);
            }
          });
          return;
        }
        if (ev.target.closest('[data-reset-balance]')) {
          prefs.setUser({ balance: 0 });
          pane.innerHTML = renderTabContent('eq');
          return;
        }
        if (ev.target.closest('#settings-open-shortcuts')) {
          openShortcutsModal();
          return;
        }
        if (ev.target.closest('#settings-reset-device')) {
          const prev = prefs.resetDevice();
          recordUndo('device settings', () => prefs.restoreDevice(prev));
          toast('Device settings reset to defaults.', 'info', {
            actionLabel: 'Undo',
            onAction: () => runUndo({ ignoreExpiry: true }),
          });
          pane.innerHTML = renderTabContent(activeTab);
        }
      });

      rootEl?.addEventListener('change', ev => {
        const el = ev.target;
        if (el.matches('[data-settings-select]')) {
          selectTab(el.value);
        } else if (el.matches('[data-set-quality]')) {
          engine.setQuality(el.value);
          toast(`Quality set to ${client.getQuality().shortLabel}.`);
        } else if (el.matches('[data-sleep-select]')) {
          if (controlling()) return;
          engine.setSleepTimer(el.value);
          const label = el.options[el.selectedIndex]?.text || el.value;
          toast(el.value === 'off' ? 'Sleep timer cancelled.' : `Sleep timer set: ${label}.`);
          announce(el.value === 'off' ? 'Sleep timer off' : `Sleep timer set to ${label}`);
        } else if (el.matches('[data-rate-select]')) {
          engine.setPlaybackRate(Number(el.value));
        } else if (el.matches('[data-user-toggle]')) {
          const key = el.dataset.userToggle;
          prefs.setUser({ [key]: el.checked });
          if (key === 'eqEnabled') {
            rootEl.querySelector('#settings-eq-grid')?.classList.toggle('is-disabled', !el.checked);
          }
        } else if (el.matches('[data-user-select]')) {
          prefs.setUser({ [el.dataset.userSelect]: el.value });
        } else if (el.matches('[data-discovery-range]')) {
          if (isKeyStepping) return;
          const pct = root.OctoRadioMix ? root.OctoRadioMix.snapDiscoveryPercent(el.value) : Number(el.value);
          commitDiscoveryDefault(pct);
        } else if (el.matches('[data-device-toggle]')) {
          prefs.setDevice({ [el.dataset.deviceToggle]: el.checked });
        } else if (el.matches('[data-device-select]')) {
          prefs.setDevice({ [el.dataset.deviceSelect]: el.value });
        } else if (el.id === 'settings-sink-select') {
          const label = el.options[el.selectedIndex]?.text || 'System Default';
          engine.setOutputDevice(el.value, label);
          toast(`Audio output switched to ${label}.`);
        }
      });

      rootEl?.addEventListener('input', ev => {
        const el = ev.target;
        if (el.matches('[data-discovery-range]')) {
          const mix = root.OctoRadioMix;
          const val = mix ? mix.snapDiscoveryPercent(el.value) : Number(el.value);
          el.style.setProperty('--range-pct', `${val}%`);
          const out = rootEl.querySelector('[data-val-for="radioDiscoveryPercent"]');
          if (out) out.textContent = `${val}%`;
          const ratioEl = rootEl.querySelector('[data-radio-ratio-copy]');
          if (ratioEl && mix) ratioEl.textContent = mix.discoveryRatioCopy(val);
          rootEl.querySelectorAll('[data-radio-mode]').forEach(b => {
            const active = Number(b.dataset.radioMode) === val;
            b.classList.toggle('active', active);
            b.setAttribute('aria-pressed', String(active));
          });
          syncSettingsDiscoveryConflict(val);
          return;
        }
        if (el.matches('[data-user-range]')) {
          const key = el.dataset.userRange;
          const val = Number(el.value);
          const min = Number(el.min);
          const max = Number(el.max);
          el.style.setProperty('--range-pct', `${((val - min) / (max - min)) * 100}%`);
          prefs.setUser({ [key]: val });
          const out = rootEl.querySelector(`[data-val-for="${key}"]`);
          if (out) {
            if (key === 'crossfadeSec') out.textContent = val > 0 ? `${val}s` : 'Off';
            else if (key === 'balance') {
              out.textContent = Math.abs(val) < 0.02 ? 'Center' : `${val > 0 ? 'R' : 'L'} ${Math.round(Math.abs(val) * 100)}%`;
              const resetBtn = rootEl.querySelector('[data-reset-balance]');
              if (resetBtn) resetBtn.disabled = Math.abs(val) < 0.02;
            }
            else out.textContent = `${val > 0 ? '+' : ''}${val} dB`;
          }
        } else if (el.matches('[data-eq-band]')) {
          const idx = Number(el.dataset.eqBand);
          const val = Number(el.value);
          const bands = prefs.getUser().eqBands.slice();
          bands[idx] = val;
          prefs.setUser({ eqEnabled: true, eqPreset: 'Custom', eqBands: bands });
          const out = rootEl.querySelector(`[data-eq-val="${idx}"]`);
          if (out) out.textContent = val > 0 ? `+${val}` : String(val);
          rootEl.querySelector('#settings-eq-grid')?.classList.remove('is-disabled');
          const eqToggle = rootEl.querySelector('[data-user-toggle="eqEnabled"]');
          if (eqToggle) eqToggle.checked = true;
          rootEl.querySelectorAll('[data-eq-preset]').forEach(b => b.classList.remove('active'));
        }
      });

      rootEl?.addEventListener('pointerdown', ev => {
        if (!ev.target.closest?.('[data-discovery-range]')) return;
        clearTimeout(discoveryKeyTimer);
        discoveryKeyTimer = null;
        isKeyStepping = false;
      });

      rootEl?.addEventListener('keydown', ev => {
        const el = ev.target;
        if (!el.matches?.('[data-discovery-range]')) return;
        if (ev.metaKey || ev.ctrlKey || ev.altKey) return;
        if (!['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown', 'Home', 'End', 'PageUp', 'PageDown'].includes(ev.key)) return;
        isKeyStepping = true;
        clearTimeout(discoveryKeyTimer);
        discoveryKeyTimer = setTimeout(() => {
          discoveryKeyTimer = null;
          isKeyStepping = false;
          const pct = root.OctoRadioMix ? root.OctoRadioMix.snapDiscoveryPercent(el.value) : Number(el.value);
          commitDiscoveryDefault(pct);
        }, 250);
      });
    }

    function openMobileMoreModal() {
      const user = client.getSession()?.username || 'Listener';
      const qLabel = client.getQuality().shortLabel;
      const qCount = engine.getSnapshot().queue.length;
      const isAdmin = ui.userProfile?.adminRole !== false;
      openModal(user, `
        <div class="modal-list">
          <button type="button" class="modal-option" data-mob-action="artists"><span>Artists</span><span>Browse</span></button>
          <button type="button" class="modal-option" data-mob-action="queue"><span>Up next queue</span><span>${qCount}</span></button>
          <button type="button" class="modal-option" data-mob-action="signal"><span>Signal Path &amp; Quality</span><span>${esc(qLabel)}</span></button>
          <button type="button" class="modal-option" data-mob-action="settings"><span>Settings &amp; Equalizer</span><span>Audio &amp; Theme</span></button>
          <button type="button" class="modal-option" data-mob-action="apps"><span>Get Octo apps</span><span>Phone &amp; desktop</span></button>
          <button type="button" class="modal-option" data-mob-action="shuffle"><span>Shuffle library</span><span>50 tracks</span></button>
          ${isAdmin ? `<a class="modal-option" href="${esc(adminHref())}" style="text-decoration:none"><span>Admin Dashboard</span><span>Server</span></a>` : ''}
          <button type="button" class="modal-option is-danger" data-mob-action="signout"><span>Sign out</span><span>Account</span></button>
        </div>`, body => {
        body.onclick = ev => {
          const btn = ev.target.closest('[data-mob-action]');
          if (!btn) return;
          const act = btn.dataset.mobAction;
          closeModal();
          if (act === 'artists') navigateRoute({ name: 'artists' });
          else if (act === 'queue') toggleQueueDrawer(true);
          else if (act === 'signal') openSignalPathModal();
          else if (act === 'settings') openSettingsModal('playback');
          else if (act === 'apps') openSettingsModal('apps');
          else if (act === 'shuffle') triggerQuickShuffle();
          else if (act === 'signout') signOutUser();
        };
      });
    }

    // ── Star & Rating Mutations ───────────────────────────────────────
    async function toggleStarSong(songId, currentlyStarred) {
      try {
        const targetId = resolveLandedSongId(songId);
        const matchIds = relatedTrackIds(songId);
        if (currentlyStarred) await client.unstar({ id: targetId });
        else await client.star({ id: targetId });
        const nextVal = !currentlyStarred;
        const nextStamp = nextVal ? new Date().toISOString() : undefined;
        for (const id of matchIds) {
          engine.updateTrackMetadata(id, { starred: nextStamp });
        }
        for (const s of ui.detailSongs) {
          if (matchIds.has(s.id)) s.starred = nextStamp;
        }
        if (typeof viewCache !== 'undefined' && viewCache) {
          if (viewCache.songs?.songs) {
            for (const s of viewCache.songs.songs) {
              if (matchIds.has(s.id)) s.starred = nextStamp;
            }
          }
          if (viewCache.songsInFlight?.songs) {
            for (const s of viewCache.songsInFlight.songs) {
              if (matchIds.has(s.id)) s.starred = nextStamp;
            }
          }
          viewCache.favorites = null;
          viewCache.albums.delete('starred');
        }
        for (const id of matchIds) {
          doc.querySelectorAll(`[data-toggle-star="${CSS.escape(id)}"]`).forEach(btn => {
            btn.setAttribute('aria-pressed', String(nextVal));
            btn.classList.toggle('is-active', nextVal);
            btn.innerHTML = `<svg class="ic"><use href="#${nextVal ? 'pi-heart-fill' : 'pi-heart'}"/></svg>`;
            if (nextVal) triggerPop(btn);
          });
          doc.querySelectorAll(`.track-row[data-song-id="${CSS.escape(id)}"]`).forEach(row => row.classList?.toggle('is-loved', nextVal));
        }
        if (typeof manage !== 'undefined') manage?.songStarred?.(matchIds, nextStamp);
        if (nextVal && matchIds.has(engine.getSnapshot().track?.id)) {
          triggerPop($('dock-heart'));
          triggerPop($('imm-heart'));
        }
        return true;
      } catch (err) {
        toast(err.message, 'error');
        return false;
      }
    }

    async function toggleStarEntity(kind, item, onChanged = null) {
      if (!item || item.id === undefined || item.id === null) return;
      if (kind === 'song') {
        const wasStarred = Boolean(item.starred);
        if (!(await toggleStarSong(item.id, wasStarred))) return;
        item.starred = wasStarred ? undefined : new Date().toISOString();
        if (typeof onChanged === 'function') onChanged();
        return;
      }
      try {
        const wasStarred = Boolean(item.starred);
        const param = kind === 'album' ? { albumId: item.id } : { artistId: item.id };
        if (wasStarred) await client.unstar(param);
        else await client.star(param);
        item.starred = wasStarred ? undefined : new Date().toISOString();
        if (typeof viewCache !== 'undefined' && viewCache) {
          viewCache.favorites = null;
          if (kind === 'album') viewCache.albums.delete('starred');
        }
        const noun = kind === 'album' ? 'album' : 'artist';
        toast(wasStarred ? `Removed ${noun} from Favorites.` : `Added ${noun} to Favorites.`, 'info', { showArt: false });
        if (typeof onChanged === 'function') onChanged();
      } catch (err) {
        toast(err.message, 'error');
      }
    }

    async function rateSong(songId, rating) {
      try {
        const targetId = resolveLandedSongId(songId);
        const matchIds = relatedTrackIds(songId);
        const current = ui.detailSongs.find(s => matchIds.has(s.id))?.userRating
          || (matchIds.has(engine.getSnapshot().track?.id) ? engine.getSnapshot().track.userRating : 0);
        const next = Number(current) === rating ? 0 : rating;
        await client.setRating(targetId, next);
        for (const id of matchIds) {
          engine.updateTrackMetadata(id, { userRating: next });
        }
        for (const s of ui.detailSongs) {
          if (matchIds.has(s.id)) s.userRating = next;
        }
        if (typeof viewCache !== 'undefined' && viewCache) {
          if (viewCache.songs?.songs) {
            for (const s of viewCache.songs.songs) {
              if (matchIds.has(s.id)) s.userRating = next;
            }
          }
          if (viewCache.songsInFlight?.songs) {
            for (const s of viewCache.songsInFlight.songs) {
              if (matchIds.has(s.id)) s.userRating = next;
            }
          }
        }
        for (const id of matchIds) {
          doc.querySelectorAll(`.track-row[data-song-id="${CSS.escape(id)}"] .star-rating`).forEach(box => {
            box.innerHTML = renderStarButtons(id, next);
          });
        }
      } catch (err) {
        toast(err.message, 'error');
      }
    }

    async function triggerQuickShuffle() {
      try {
        const songs = await client.getRandomSongs(50);
        if (!songs.length) { toast('No songs in your library yet.'); return; }
        const msg = `Shuffling ${songs.length} tracks.`;
        const toasted = playTracksWithUndo(songs, 0, { toastMessage: msg });
        if (!toasted) toast(msg, 'info', { track: songs[0] });
      } catch (err) {
        toast(err.message, 'error');
      }
    }

    function signOutUser() {
      if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
      if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
      if (typeof closeTrackMenu === 'function') closeTrackMenu();
      if (typeof closeItemContextMenu === 'function') closeItemContextMenu();
      if (typeof closeModal === 'function' && typeof isOverlayActive === 'function' && isOverlayActive($('modal-backdrop'))) closeModal();
      if (typeof stopInitialLibraryScanWatch === 'function') stopInitialLibraryScanWatch();
      if (typeof ui.closeSongsFilterMenu === 'function') ui.closeSongsFilterMenu();
      if (typeof closeCommandPalette === 'function') closeCommandPalette({ restoreFocus: false });
      if (typeof clearViewCache === 'function') clearViewCache();
      ui.pages?.forget();
      if (typeof resetAcquisitions === 'function') resetAcquisitions();
      if (manage) manage.destroy();
      manage = null;
      if (capabilities) capabilities.reset();
      ui.stagePage = '';
      ui.stageKept = false;
      ui.userProfile = null;
      ui.dashboardPort = null;
      ui.extensions = [];
      ui.extensionsRead = false;
      ui.extensionsTries = 0;
      if (ui.extensionsTimer) clearTimeout(ui.extensionsTimer);
      ui.extensionsTimer = null;
      ui.supportsRadioDiscovery = false;
      ui.supportsSongFix = false;
      ui.supportsStreamVersions = false;
      ui.supportsManage = false;
      ui.supportsLyricsChoice = false;
      ui.supportsRadioFollowUp = false;
      ui.supportsConnect = false;
      ui.supportsConnectPlaces = false;
      ui.profilePromise = null;
      ui.playlists = [];
      ui.activePlaylistId = '';
      ui.detailSongs = [];
      ui.detailAlbum = null;
      ui.detailArtist = null;
      ui.stageTracks?.clear?.();
      ui.stageAlbums?.clear?.();
      ui.stageArtists?.clear?.();
      ui.albumsLoaded = [];
      ui.albumOffset = 0;
      ui.lastArtId = '';
      ui.expectedHash = '';
      if (ui.radioStations && typeof ui.radioStations.clear === 'function') ui.radioStations.clear();
      ui.historyStack = [];
      ui.forwardStack = [];
      if (typeof syncHistoryButtons === 'function') syncHistoryButtons();
      if (typeof renderSidebarPlaylists === 'function') renderSidebarPlaylists([]);
      const topbarAdmin = $('btn-topbar-admin');
      if (topbarAdmin) topbarAdmin.hidden = true;
      const attNav = $('sidebar-nav-attention');
      if (attNav) attNav.hidden = true;
      const attBadge = $('sidebar-attention-badge');
      if (attBadge) attBadge.textContent = '';
      const trashNav = $('sidebar-nav-trash');
      if (trashNav) trashNav.hidden = true;
      const wantNav = $('sidebar-nav-wanted');
      if (wantNav) wantNav.hidden = true;
      $('ambient-art')?.classList.remove('has-art');
      if (typeof wash !== 'undefined' && wash) wash.setPlaying(false);
      if (typeof clearNowPlayingLight === 'function') {
        clearNowPlayingLight(doc, typeof wash !== 'undefined' ? wash : null);
      } else if (typeof wash !== 'undefined' && wash) {
        wash.clearCover();
      }
      lastLiveSig = 'idle';
      publishLiveState(null, window.localStorage, liveChannel);
      updateDynamicFavicon(doc, '', faviconState);
      syncBufferingVisual(false);
      if (typeof leaveConnect === 'function') leaveConnect();
      if (typeof connectStore === 'function') connectOffers?.forget(connectStore());
      if (typeof engine?.setSleepTimer === 'function') engine.setSleepTimer('off');
      engine.clearQueue();
      const curSession = client.getSession?.();
      if (typeof fetch === 'function' && curSession?.mode === 'apiKey' && curSession.apiKey) {
        fetch('/api/auth/me/api-keys/current', {
          method: 'DELETE',
          credentials: 'same-origin',
          headers: { 'X-Octo-Api-Key': curSession.apiKey },
        }).catch(() => {});
      }
      client.signOut();
      showAuthScreen();
    }

    function showAuthScreen(errorMsg = '') {
      if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
      if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
      if (typeof closeTrackMenu === 'function') closeTrackMenu();
      if (typeof closeCommandPalette === 'function') closeCommandPalette({ restoreFocus: false });
      $('app-shell').hidden = true;
      $('player-dock').hidden = true;
      $('mobile-tabs').hidden = true;
      $('auth-screen').hidden = false;
      const err = $('auth-error');
      err.hidden = !errorMsg;
      err.textContent = errorMsg;
      ui.firstVisit?.arrive();
      $($('auth-user')?.value && $('auth-pass')?.value ? 'auth-submit' : 'auth-user')?.focus();
    }

    function showShell() {
      $('auth-screen').hidden = true;
      $('app-shell').hidden = false;
      $('player-dock').hidden = false;
      $('mobile-tabs').hidden = false;
      const username = (client.getSession()?.username || 'Listener').trim() || 'Listener';
      const initial = username.charAt(0).toUpperCase();
      const userEl = $('sidebar-user');
      if (userEl) userEl.textContent = username;
      const avatarEl = $('sidebar-avatar');
      if (avatarEl) avatarEl.textContent = initial;
      const mobileAvatarEl = $('mobile-avatar');
      if (mobileAvatarEl) mobileAvatarEl.textContent = initial;
      const roleEl = $('sidebar-role');
      if (roleEl) roleEl.textContent = 'Listener';
      if (typeof syncHistoryButtons === 'function') syncHistoryButtons();
      renderPlayerChrome(engine.getSnapshot());
      if (typeof window !== 'undefined' && typeof window.requestAnimationFrame === 'function') {
        window.requestAnimationFrame(() => syncNavThumb(true));
      } else {
        syncNavThumb(true);
      }
    }

    // Resolves to the signed-in profile, or null when it couldn't be read within 10 seconds
    async function hydrateUserProfile() {
      const username = client.getSession()?.username || '';
      if (username && prefs) prefs.setActiveUser(username);
      const extPromise = typeof client.getOpenSubsonicExtensions === 'function'
        ? client.getOpenSubsonicExtensions({ timeoutMs: 10000 }).catch(err => (hasNoExtensionsCall(err) ? [] : null))
        : Promise.resolve([]);
      const userPromise = (typeof client.getUser === 'function' && username)
        ? client.getUser(username, { timeoutMs: 10000 }).catch(() => null)
        : Promise.resolve(null);
      const dashboardPromise = userPromise.then(readDashboardPort);
      const [exts, prof, dashboardPort] = await Promise.all([extPromise, userPromise, dashboardPromise]);
      if ((client.getSession()?.username || '') !== username) return null;
      ui.dashboardPort = dashboardPort;
      if (Array.isArray(exts)) applyExtensions(exts);
      else if (!ui.extensionsRead) askExtensionsAgain();
      if (!prof) return null;
      ui.userProfile = prof;
      const adminLink = $('sidebar-admin-link');
      if (adminLink) adminLink.hidden = prof.adminRole === false;
      const topbarAdmin = $('btn-topbar-admin');
      if (topbarAdmin) topbarAdmin.hidden = prof.adminRole === false;
      for (const link of [adminLink, topbarAdmin]) {
        if (link) link.href = adminHref();
      }
      const roleEl = $('sidebar-role');
      if (roleEl) roleEl.textContent = prof.adminRole === false ? 'Listener' : 'Owner';
      const immShare = $('imm-share');
      if (immShare) immShare.hidden = prof.shareRole === false;
      if (typeof syncUpgradePromo === 'function') syncUpgradePromo();
      if (typeof isCommandPaletteOpen === 'function' && isCommandPaletteOpen()) {
        renderCommandPalette({ preserveActiveId: cmdPalette.items[cmdPalette.activeIdx]?.id || '' });
      }
      return prof;
    }

    function applyExtensions(extList) {
      const offered = ui.supportsRadioDiscovery;
      ui.extensions = extList;
      ui.extensionsRead = true;
      ui.extensionsTries = 0;
      if (ui.extensionsTimer) clearTimeout(ui.extensionsTimer);
      ui.extensionsTimer = null;
      ui.supportsRadioDiscovery = typeof hasRadioDiscoveryExtension === 'function' ? hasRadioDiscoveryExtension(extList) : false;
      const hasExt = (name, ver = 1) => (
        typeof hasOpenSubsonicExtension === 'function'
          ? hasOpenSubsonicExtension(extList, name, ver)
          : extList.some(e => (typeof e === 'string' ? e === name : (e?.name === name && (!Array.isArray(e.versions) || e.versions.some(v => Number(v) >= ver)))))
      );
      ui.supportsSongFix = hasExt('octoSongFix', 1);
      ui.supportsStreamVersions = hasExt('octoStreamVersions', 1);
      ui.supportsManage = hasExt('octoManage', 1);
      ui.supportsLyricsChoice = hasExt('octoLyrics', 1);
      ui.supportsRadioFollowUp = hasExt('octoRadioFollowUp', 1);
      ui.supportsConnect = hasExt('octoConnect', 1);
      ui.supportsConnectPlaces = hasExt('octoConnect', 2);
      if (typeof syncConnect === 'function') syncConnect();
      if (offered !== ui.supportsRadioDiscovery && typeof renderPlayerChrome === 'function') renderPlayerChrome(engine.getSnapshot());
    }

    function hasNoExtensionsCall(err) {
      return [30, 70].includes(Number(err?.code)) || /HTTP (404|405|410|501)\b/.test(String(err?.message || ''));
    }

    function askExtensionsAgain() {
      if (ui.extensionsTimer) clearTimeout(ui.extensionsTimer);
      ui.extensionsTimer = setTimeout(() => { ui.profilePromise = hydrateUserProfile(); }, Math.min(30000, 1000 * 2 ** ui.extensionsTries));
      ui.extensionsTries += 1;
    }

    /** The dashboard's own port for an admin, or null when it shares this page's port or can't be read. */
    async function readDashboardPort(prof) {
      if (!prof || prof.adminRole === false || typeof client.call !== 'function') return null;
      try {
        const answer = await client.call('getDashboardAddress', {}, null, { timeoutMs: 10000 });
        return answer?.dashboardAddress?.split ? answer.dashboardAddress.port ?? null : null;
      } catch {
        return null;
      }
    }

    /** A link to the server dashboard's `path` from this page, on its own port when the server named one. */
    function adminHref(path = '/admin') {
      return dashboardHref(ui.dashboardPort, globalThis.location?.hostname, path);
    }

    async function enterApp() {
      showShell();
      ui.firstVisit?.remember();
      ui.profilePromise = hydrateUserProfile();
      // The server's library tools load beside the profile; routes that need them wait on
      // their own, so the rest of the app never waits for them
      startLibraryTools();
      await ui.profilePromise;
      const initialRoute = parseRouteHash(window.location.hash);
      await Promise.all([
        refreshSidebarPlaylists(),
        typeof resumeAcquisitions === 'function' ? resumeAcquisitions() : Promise.resolve(),
        restoreQueueAfterConnect(),
        (ui.pages?.begin(), openRoute(initialRoute, { updateHash: !window.location.hash })),
      ]);
    }

    async function restoreQueueAfterConnect() {
      if (connectWanted()) {
        const waitedUntil = Date.now() + 1500;
        while (['off', 'connecting'].includes(connect.getStatus()) && Date.now() < waitedUntil) {
          await new Promise(resolve => setTimeout(resolve, 50));
        }
        const view = connect.getView();
        const elsewhere = view.devices.find(d => d.deviceId === view.activeDeviceId && d.deviceId !== view.selfDeviceId);
        if (elsewhere?.playing) return;
      }
      await localEngine.restoreSavedQueue();
    }

    connectUi = root.OctoConnectUi.createConnectUi({
      doc,
      connect,
      remote,
      identity: connectIdentity,
      onRenamed: () => connectBridge?.connected(),
      pauseDevice: id => connect.command(id, { type: 'pause' }),
      offers: connectOffers,
      unlockAudio: () => localEngine.unlockAudio(),
      coverUrl: id => client.coverArtUrl?.(id, 96) || '',
      stripVisible: () => !isOverlayActive($('immersive-view')),
      getSettings: () => connectSettings,
      setSettings: setConnectSettings,
      supported: () => Boolean(ui.supportsConnect),
      signedIn: () => client.isSignedIn(),
      localSnapshot: () => localEngine.getSnapshot(),
      playHere: () => localEngine.play(),
      renderChrome: snap => {
        renderPlayerChrome(snap);
        if (snap?.remote) syncRemoteMediaSession(snap);
      },
      renderTick: snap => renderPlaybackTick(snap),
      toast,
      esc,
      clampPopover: clampPopoverToViewport,
      backLayers: ui.backLayers && window.matchMedia?.('(max-width: 768px), (pointer: coarse)').matches ? ui.backLayers : null,
    });
    connectUi.bind();

    // ── Event Wiring ──────────────────────────────────────────────────
    window.addEventListener('hashchange', ev => {
      ui.pages?.sync();
      const newHash = window.location.hash;
      if (ui.expectedHash) {
        const expected = ui.expectedHash;
        ui.expectedHash = '';
        if (newHash === expected) return;
      }
      if (!client.isSignedIn()) return;
      const oldHash = extractHashFromUrl(ev?.oldURL);
      if (ev?.oldURL && oldHash === newHash) return;
      const route = parseRouteHash(newHash);
      const proceed = () => {
        reconcileHistoryOnHashChange(oldHash, newHash);
        ui.pages?.arrive(oldHash, newHash, { stay: opensOverPage(newHash) });
        openRoute(route, { updateHash: false });
      };
      if (manage && manage.holdsRoute(route, ev?.oldURL, proceed)) return;
      proceed();
    });

    // A page restored from the browser's back cache asks the server again what it offers
    window.addEventListener('pageshow', ev => {
      if (ev.persisted && client.isSignedIn()) loadCapabilities(true);
      if (ev.persisted && connectWanted()) connect.resume();
    });
    window.addEventListener('pagehide', () => {
      stopInitialLibraryScanWatch();
      localEngine.flushOwedSave();
      remote.release();
      connect.leave();
    });

    window.addEventListener('online', () => {
      if (ui.extensionsTimer) ui.profilePromise = hydrateUserProfile();
      if (connectWanted()) connect.reconnect();
      localEngine.retryOwedSave();
    });

    let wakeWall = Date.now();
    let wakeMono = performance.now();
    setInterval(() => {
      const wall = Date.now();
      const mono = performance.now();
      const slept = (wall - wakeWall) - (mono - wakeMono) > 20000;
      wakeWall = wall;
      wakeMono = mono;
      if (slept && connectWanted()) connect.reconnect();
    }, 15000);

    doc.addEventListener('visibilitychange', () => {
      if (doc.hidden) {
        stopAcquisitionPoll();
        pauseInitialLibraryScanWatch();
        localEngine.flushOwedSave();
      } else if (client.isSignedIn()) {
        if (hasInFlightAcquisitions()) pollAcquisitions();
        resumeInitialLibraryScanWatch();
        if (connectWanted()) connect.resume();
        localEngine.retryOwedSave();
      }
    });

    function fillSignInFromLink() {
      const [route, query = ''] = String(window.location?.hash || '').split('?');
      if (route !== '#/signin') return;
      const link = new URLSearchParams(query);
      $('auth-user').value = link.get('user') || '';
      $('auth-pass').value = link.get('password') || '';
      window.history?.replaceState(null, '', '#/');
    }
    fillSignInFromLink();

    let oidcStatus = { enabled: false, providerName: 'SSO', disablePasswordLogin: false };

    function applyOidcAuthUi() {
      const oidcBtn = $('auth-oidc-btn');
      const ssoOnly = oidcStatus.enabled && oidcStatus.disablePasswordLogin && ui.authMode !== 'apiKey';
      if (oidcBtn) {
        oidcBtn.textContent = `Sign in with ${oidcStatus.providerName}`;
        oidcBtn.hidden = !oidcStatus.enabled;
        oidcBtn.className = ssoOnly ? 'hz-go' : 'hz-quiet';
      }
      const passFields = $('auth-pass-fields');
      const submitBtn = $('auth-submit');
      if (passFields && ui.authMode !== 'apiKey') passFields.hidden = ssoOnly;
      if (submitBtn) submitBtn.hidden = ssoOnly;
      const modePass = $('auth-mode-pass');
      if (modePass) {
        modePass.textContent = oidcStatus.disablePasswordLogin ? 'Back to SSO sign-in' : 'Use your password instead';
      }
    }

    function loadOidcStatus() {
      if (typeof fetch !== 'function') return;
      fetch('/api/auth/oidc/status', { credentials: 'same-origin' })
        .then(r => (r.ok ? r.json() : null))
        .then(info => {
          if (info?.enabled) {
            oidcStatus = {
              enabled: true,
              providerName: String(info.providerName || 'SSO').trim() || 'SSO',
              disablePasswordLogin: Boolean(info.disablePasswordLogin),
            };
            applyOidcAuthUi();
          }
        })
        .catch(() => {});
    }
    loadOidcStatus();

    async function consumeOidcCallback() {
      const rawHash = String(window.location?.hash || '');
      if (rawHash.startsWith('#oidc=1&')) {
        const params = new URLSearchParams(rawHash.slice(1));
        const apiKey = params.get('apiKey') || '';
        const username = params.get('user') || '';
        window.history?.replaceState(null, '', `${window.location.pathname}${window.location.search}#/`);
        if (apiKey) {
          try {
            await client.signIn({ mode: 'apiKey', username, apiKey });
            return { signedIn: true, error: '' };
          } catch (e) {
            return { signedIn: false, error: signInWords(e) };
          }
        }
      }
      try {
        const qs = new URLSearchParams(window.location?.search || '');
        const oidcErr = qs.get('oidc_error');
        if (oidcErr) {
          qs.delete('oidc_error');
          const next = qs.toString();
          window.history?.replaceState(null, '', `${window.location.pathname}${next ? `?${next}` : ''}${window.location.hash}`);
          return { signedIn: false, error: oidcErr };
        }
      } catch {}
      return { signedIn: false, error: '' };
    }

    function setAuthMode(mode) {
      const byKey = mode === 'apiKey';
      ui.authMode = mode;
      $('auth-pass-fields').hidden = byKey;
      $('auth-key-fields').hidden = !byKey;
      $('auth-mode-key').hidden = byKey;
      $('auth-mode-pass').hidden = !byKey;
      window.OctoSignIn.say($('auth-error'), '');
      applyOidcAuthUi();
      $(byKey ? 'auth-apikey' : 'auth-user')?.focus();
    }
    $('auth-mode-pass')?.addEventListener('click', () => setAuthMode('password'));
    $('auth-mode-key')?.addEventListener('click', () => setAuthMode('apiKey'));

    $('auth-form')?.addEventListener('submit', async ev => {
      ev.preventDefault();
      const sign = window.OctoSignIn;
      const form = $('auth-form');
      const err = $('auth-error');
      const btn = $('auth-submit');
      const byKey = ui.authMode === 'apiKey';
      const secret = $(byKey ? 'auth-apikey' : 'auth-pass');
      sign.say(err, '');
      sign.busy(form, btn, 'Checking');
      try {
        await client.signIn(byKey
          ? { mode: 'apiKey', apiKey: secret.value }
          : { mode: 'token', username: $('auth-user').value, password: secret.value });
        $('auth-pass').value = '';
        $('auth-apikey').value = '';
        await enterApp();
        sign.busy(form, btn, '');
      } catch (e) {
        const refused = isSubsonicAuthError(e);
        sign.busy(form, btn, '');
        if (refused) secret.value = '';
        sign.say(err, signInWords(e), refused ? secret : null);
        (byKey || $('auth-user').value.trim() ? secret : $('auth-user')).focus();
      }
    });

    function setAccountMenuOpen(open, anchorEl = null) {
      const menu = $('account-menu');
      const trigger = anchorEl || ui.accountAnchor || $('sidebar-account');
      if (!menu || !trigger) return;
      if (open) ui.accountAnchor = trigger;
      $('sidebar-account')?.setAttribute('aria-expanded', String(open && trigger === $('sidebar-account')));
      $('btn-mobile-account')?.setAttribute('aria-expanded', String(open && trigger === $('btn-mobile-account')));
      if (open) {
        if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
        if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
        if (typeof closeTrackMenu === 'function') closeTrackMenu();
        if (typeof closeItemContextMenu === 'function') closeItemContextMenu();
        const nameEl = $('account-menu-name');
        if (nameEl) nameEl.textContent = $('sidebar-user')?.textContent || 'Listener';
        const roleEl = $('account-menu-role');
        if (roleEl) roleEl.textContent = $('sidebar-role')?.textContent || 'Listener';
        const avEl = $('account-menu-avatar');
        if (avEl) avEl.textContent = $('sidebar-avatar')?.textContent || '';
        menu.classList?.remove?.('is-open', 'is-closing', 'is-up');
        menu.hidden = false;
        const r = trigger.getBoundingClientRect();
        const winW = window.innerWidth || 1280;
        const winH = window.innerHeight || 800;
        const menuW = menu.offsetWidth || 248;
        const menuH = menu.offsetHeight || 260;
        let openedUp = false;
        menu.style.width = '';
        if (trigger === $('sidebar-account') && winW > 768) {
          const isRail = doc.body.classList.contains('sidebar-rail');
          if (isRail) {
            const left = Math.max(12, Math.min(72, winW - menuW - 12));
            let top = Math.max(12, Math.min(Math.round(r.top), Math.max(12, winH - menuH - 12)));
            const dock = $('player-dock');
            if (dock && !dock.hidden) {
              const dockRect = dock.getBoundingClientRect();
              const hitsDockX = dockRect.width > 0 && left < dockRect.right + 8 && (left + menuW) > dockRect.left - 8;
              if (hitsDockX && dockRect.height > 0 && (top + menuH) > dockRect.top - 10) {
                top = Math.max(12, Math.round(dockRect.top - 10 - menuH));
              }
            }
            menu.style.right = '';
            menu.style.bottom = 'auto';
            menu.style.left = `${Math.round(left)}px`;
            menu.style.top = `${top}px`;
            menu.style.transformOrigin = 'top left';
          } else if (r.top < winH / 2) {
            const left = Math.max(12, Math.min(r.left, winW - menuW - 12));
            const top = Math.max(12, Math.min(Math.round(r.bottom + 6), Math.max(12, winH - menuH - 12)));
            menu.style.right = '';
            menu.style.bottom = 'auto';
            menu.style.left = `${Math.round(left)}px`;
            menu.style.top = `${top}px`;
            menu.style.transformOrigin = 'top left';
          } else {
            const left = Math.max(12, Math.min(12, winW - menuW - 12));
            let anchorBottom = r.top - 8;
            const dock = $('player-dock');
            if (dock && !dock.hidden) {
              const dockRect = dock.getBoundingClientRect();
              const hitsDockX = dockRect.width > 0 && left < dockRect.right + 8 && (left + menuW) > dockRect.left - 8;
              if (hitsDockX && dockRect.height > 0) {
                anchorBottom = Math.min(anchorBottom, dockRect.top - 10);
              }
            }
            const top = Math.max(12, Math.round(anchorBottom - menuH));
            menu.style.right = '';
            menu.style.bottom = '';
            menu.style.left = `${Math.round(left)}px`;
            menu.style.top = `${top}px`;
            menu.style.transformOrigin = 'bottom left';
            openedUp = true;
          }
        } else {
          const top = Math.max(12, Math.min(Math.round(r.bottom + 10), Math.max(12, winH - menuH - 12)));
          const right = Math.max(8, Math.min(Math.round(winW - r.right), Math.max(8, winW - menuW - 8)));
          menu.style.left = '';
          menu.style.bottom = '';
          menu.style.top = `${top}px`;
          menu.style.right = `${right}px`;
          menu.style.transformOrigin = 'top right';
        }
        if (openedUp) menu.classList?.add?.('is-up');
        else menu.classList?.remove?.('is-up');
        openOverlay(menu);
        const first = menu.querySelector('.menu-item:not([hidden])');
        if (first) first.focus();
      } else {
        closeOverlay(menu, 160);
      }
    }
    $('sidebar-account')?.addEventListener('click', ev => {
      ev.stopPropagation();
      setAccountMenuOpen(!isOverlayActive($('account-menu')), $('sidebar-account'));
    });
    $('btn-mobile-account')?.addEventListener('click', ev => {
      ev.stopPropagation();
      setAccountMenuOpen(!isOverlayActive($('account-menu')), $('btn-mobile-account'));
    });
    $('account-menu')?.addEventListener('click', ev => {
      if (ev.target.closest('.menu-item')) setAccountMenuOpen(false);
    });
    $('account-menu')?.addEventListener('keydown', ev => {
      if (ev.key !== 'ArrowDown' && ev.key !== 'ArrowUp') return;
      ev.preventDefault();
      const items = Array.from($('account-menu').querySelectorAll('.menu-item')).filter(el => !el.hidden);
      const at = items.indexOf(doc.activeElement);
      const next = ev.key === 'ArrowDown' ? (at + 1) % items.length : (at - 1 + items.length) % items.length;
      items[next]?.focus();
    });
    doc.addEventListener('click', ev => {
      const menu = $('account-menu');
      if (menu && isOverlayActive(menu) && !menu.contains(ev.target)) setAccountMenuOpen(false);
      const ctxMenu = $('item-context-menu');
      if (ctxMenu && isOverlayActive(ctxMenu) && !ctxMenu.contains(ev.target)) closeItemContextMenu();
      const pop = $('radio-mix-popover');
      const liveTrigger = getRadioMixTrigger();
      if (pop && !pop.hidden && !pop.contains(ev.target) && ev.target !== liveTrigger && !liveTrigger?.contains?.(ev.target)) {
        setRadioMixPopoverOpen(false);
      }
      const tm = $('track-action-menu');
      if (tm && !tm.hidden && !tm.contains(ev.target) && ev.target !== trackMenuTriggerEl && !trackMenuTriggerEl?.contains?.(ev.target)) {
        setTrackMenuOpen(false);
      }
      const trackMenuEl = $('track-menu');
      if (
        trackMenuEl
        && isOverlayActive(trackMenuEl)
        && !trackMenuEl.contains(ev.target)
        && ev.target !== trackMenuState?.triggerEl
        && !trackMenuState?.triggerEl?.contains?.(ev.target)
      ) {
        closeTrackMenu();
      }
    });

    $('track-menu')?.addEventListener('click', ev => {
      const btn = ev.target?.closest?.('[data-track-menu-action]');
      if (!btn) return;
      ev.stopPropagation();
      const handler = trackMenuState?.actions?.get(btn.dataset.trackMenuAction);
      const from = trackMenuState?.triggerEl || null;
      closeTrackMenu();
      if (typeof handler === 'function') handler(from);
    });

    $('track-menu')?.addEventListener('keydown', ev => {
      if (ev.key === 'Tab') {
        closeTrackMenu({ restoreFocus: true });
        return;
      }
      if (ev.key !== 'ArrowDown' && ev.key !== 'ArrowUp' && ev.key !== 'Home' && ev.key !== 'End') return;
      ev.preventDefault();
      const menu = $('track-menu');
      const items = Array.from(menu.querySelectorAll('.menu-item')).filter(el => !el.hidden);
      if (!items.length) return;
      const at = items.indexOf(doc.activeElement);
      let next = 0;
      if (ev.key === 'ArrowDown') next = (at + 1) % items.length;
      else if (ev.key === 'ArrowUp') next = (at - 1 + items.length) % items.length;
      else if (ev.key === 'End') next = items.length - 1;
      items[next]?.focus();
    });
    doc.addEventListener('contextmenu', ev => {
      if (!ev.defaultPrevented && isItemContextMenuOpen()) closeItemContextMenu();
    });

    let itemMenuState = null;

    function isItemContextMenuOpen() {
      const menu = $('item-context-menu');
      return Boolean(menu && isOverlayActive(menu));
    }

    function closeItemContextMenu({ restoreFocus = false } = {}) {
      const menu = $('item-context-menu');
      const prev = itemMenuState;
      itemMenuState = null;
      ui.keeper?.release('item-context-menu');
      if (menu && !menu.hidden) {
        closeOverlay(menu, 140);
      }
      if (restoreFocus && prev?.triggerEl && typeof prev.triggerEl.focus === 'function') {
        try {
          prev.triggerEl.focus({ preventScroll: true });
          if (doc.activeElement !== prev.triggerEl) prev.triggerEl.closest?.('[data-m-grid]')?.focus({ preventScroll: true });
        } catch {}
      }
    }

    function openItemContextMenu(opts) {
      const menu = $('item-context-menu');
      if (!menu || !opts) return;
      if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
      if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
      if (typeof closeTrackMenu === 'function') closeTrackMenu();
      if (typeof setAccountMenuOpen === 'function' && isOverlayActive($('account-menu'))) {
        setAccountMenuOpen(false);
      }
      if (typeof manage !== 'undefined' && manage?.closePop) manage.closePop();
      if (typeof ui !== 'undefined' && typeof ui.closeSongsFilterMenu === 'function') ui.closeSongsFilterMenu();

      const kind = opts.kind === 'album' ? 'album' : (opts.kind === 'artist' ? 'artist' : 'song');
      const item = opts.item || (Array.isArray(opts.items) ? opts.items[0] : null);
      const items = Array.isArray(opts.items) && opts.items.length ? opts.items : (item ? [item] : []);
      const count = Number(opts.count) || items.length || 1;
      const isMulti = Boolean(opts.isMultiSelection && count > 1);
      if (!item && !isMulti) return;

      const isExternal = !isMulti && Boolean(item && typeof isExternalLive === 'function' && isExternalLive(item));
      const caps = typeof capabilities !== 'undefined' && capabilities?.current ? capabilities.current() : null;
      const canManage = Boolean(caps?.canManage && !isExternal);
      const maxEntries = (typeof root !== 'undefined' && root.OctoManageCore?.MAX_ENTRIES) || 5000;
      const actions = new Map();
      const rows = [];

      const addItem = (id, label, icon, handler, { danger = false } = {}) => {
        actions.set(id, handler);
        rows.push(
          `<button type="button" class="menu-item${danger ? ' is-danger' : ''}" role="menuitem" data-ctx-action="${esc(id)}"><svg class="ic" aria-hidden="true"><use href="#${esc(icon)}"/></svg><span>${esc(label)}</span></button>`,
        );
      };

      const buildTarget = () => {
        if (opts.selection) {
          return {
            kind,
            ids: Array.isArray(opts.ids) ? opts.ids : items.map(x => String(x.id)),
            items,
            count,
            selection: opts.selection,
          };
        }
        if (typeof manage !== 'undefined' && manage?.buildSingleTarget && item) {
          return manage.buildSingleTarget(kind, item);
        }
        if (!item || item.id === undefined || item.id === null) return null;
        const id = String(item.id);
        return {
          kind,
          ids: [id],
          items: [item],
          count: 1,
          selection: { mode: 'ids', ids: [id], stamps: item?.stamp ? { [id]: item.stamp } : {} },
        };
      };

      const runInspect = focus => {
        if (typeof opts.onInspect === 'function') {
          opts.onInspect(focus);
        } else if (typeof manage !== 'undefined' && manage?.openInspector) {
          const target = buildTarget();
          if (target) manage.openInspector({ ...target, focus });
        }
      };

      const runSplit = () => {
        if (typeof opts.onSplit === 'function') {
          opts.onSplit();
        } else if (typeof manage !== 'undefined' && manage?.splitTarget) {
          const target = buildTarget();
          if (target) manage.splitTarget(target);
        }
      };

      const runRemove = () => {
        if (typeof opts.onRemove === 'function') {
          opts.onRemove();
        } else if (typeof manage !== 'undefined' && manage?.removeTarget) {
          const target = buildTarget();
          if (target) manage.removeTarget(target);
        }
      };

      const noun = kind === 'album'
        ? (count === 1 ? 'album' : 'albums')
        : (kind === 'artist' ? (count === 1 ? 'artist' : 'artists') : (count === 1 ? 'song' : 'songs'));
      let headArt = '';
      let headTitle = '';
      let headSub = '';
      if (isMulti) {
        headArt = '<span class="item-menu-art is-badge" aria-hidden="true"><svg class="ic"><use href="#pi-check"/></svg></span>';
        headTitle = `${count.toLocaleString('en-US')} ${noun} selected`;
        headSub = 'Bulk actions';
      } else {
        headTitle = kind === 'song'
          ? (item.title || 'Untitled')
          : (item.name || item.title || item.album || (kind === 'artist' ? 'Unknown artist' : 'Untitled Album'));
        if (kind === 'song') {
          headSub = [item.artist, item.album].filter(Boolean).join(' · ');
        } else if (kind === 'album') {
          headSub = [item.artist, item.year ? String(item.year) : ''].filter(Boolean).join(' · ');
        } else {
          headSub = item.albumCount !== undefined
            ? `${item.albumCount} ${Number(item.albumCount) === 1 ? 'album' : 'albums'}`
            : 'Artist';
        }
        const coverId = item.coverArt || (kind === 'song' ? (item.albumId || item.id) : (kind === 'album' ? item.id : ''));
        const artUrl = coverId && typeof client?.coverArtUrl === 'function' ? client.coverArtUrl(coverId, 96) : '';
        const fallbackIcon = kind === 'artist' ? 'pi-users' : (kind === 'album' ? 'pi-disc' : 'pi-note');
        headArt = `<span class="item-menu-art${kind === 'artist' ? ' is-round' : ''}" aria-hidden="true">${artUrl ? `<img src="${esc(artUrl)}" alt="" />` : `<svg class="ic"><use href="#${fallbackIcon}"/></svg>`}</span>`;
      }

      if (!isMulti || kind === 'song' || kind === 'album' || kind === 'artist') {
        addItem('play', 'Play now', 'pi-play', () => {
          if (typeof opts.onPlay === 'function') opts.onPlay();
          else if (kind === 'song') playTracksWithUndo(items, 0);
          else playManagedItems(kind, items);
        });
        if (isExternal) {
          addItem('add-library', 'Add to library', 'pi-plus', () => {
            if (kind === 'song') requestAddSong(item.id, item.title || '');
            else if (kind === 'album') requestAddAlbum(item.id, item.name || item.title || '', item.artist || '');
          });
        } else {
          const allStarred = isMulti
            ? (items.length > 0 && items.every(it => Boolean(it?.starred)))
            : Boolean(item?.starred);
          addItem(
            'favorite',
            allStarred ? 'Remove from favorites' : 'Favorite',
            allStarred ? 'pi-heart-fill' : 'pi-heart',
            () => {
              if (typeof opts.onToggleFavorite === 'function') opts.onToggleFavorite();
              else if (kind === 'song') favoriteFromMenu(item, allStarred).then(() => opts.onFavoriteChanged?.());
              else toggleStarEntity(kind, item, opts.onFavoriteChanged || null);
            },
          );
        }
        if (!isMulti && typeof startQuickRadio === 'function') {
          const runEntityRadio = async isDiscovery => {
            if (kind === 'song') {
              startQuickRadio(item, `${item.title || 'Song'} radio`, isDiscovery);
            } else if (kind === 'album' && item?.id) {
              try {
                const alb = await client.getAlbum(item.id);
                const seed = (alb?.song || [])[0];
                if (seed) startQuickRadio(seed, `${item.name || item.title || 'Album'} radio`, isDiscovery);
                else toast('No songs found to start radio.', 'error');
              } catch (err) {
                toast(err.message || 'Could not start album radio.', 'error');
              }
            } else if (kind === 'artist' && item?.id) {
              try {
                const art = await client.getArtist(item.id);
                const firstAlbumId = (art?.album || [])[0]?.id || '';
                if (!firstAlbumId) {
                  toast('No songs found to start radio.', 'error');
                  return;
                }
                const alb = await client.getAlbum(firstAlbumId);
                const seed = (alb?.song || [])[0];
                if (seed) startQuickRadio(seed, `${item.name || 'Artist'} radio`, isDiscovery, String(item.id));
                else toast('No songs found to start radio.', 'error');
              } catch (err) {
                toast(err.message || 'Could not start artist radio.', 'error');
              }
            }
          };
          addItem('start-radio', 'Start radio', 'pi-radio', () => { runEntityRadio(false); });
          if (ui?.supportsRadioDiscovery) {
            addItem('discovery-radio', 'Discovery radio', 'pi-signal', () => { runEntityRadio(true); });
          }
        }
        addItem('play-next', 'Play next', 'pi-queue', () => {
          if (typeof opts.onPlayNext === 'function') opts.onPlayNext();
          else playNextItems(kind, items);
        });
        addItem('queue', 'Add to queue', 'pi-playlist-add', () => {
          if (typeof opts.onAddToQueue === 'function') opts.onAddToQueue();
          else enqueueItems(kind, items);
        });
        if (kind === 'song' || kind === 'album') {
          addItem('playlist', 'Add to playlist', 'pi-plus', () => {
            if (typeof opts.onAddToPlaylist === 'function') opts.onAddToPlaylist();
            else addItemsToPlaylist(kind, items);
          });
        }
        if (!isMulti && kind === 'song' && item?.albumId) {
          addItem('go-album', 'Go to album', 'pi-disc', () => navigateRoute({ name: 'album', id: String(item.albumId) }));
        }
        if (!isMulti && (kind === 'song' || kind === 'album') && item?.artistId) {
          addItem('go-artist', 'Go to artist', 'pi-users', () => navigateRoute({ name: 'artist', id: String(item.artistId) }));
        }
        if (!isMulti && kind === 'song') {
          const words = typeof SONG_FIX_WORDS !== 'undefined' ? SONG_FIX_WORDS : { menuFix: 'Fix this song', menuDetails: 'Song details' };
          if (typeof openSongDetailsModal === 'function') {
            addItem('song-details', words.menuDetails, 'pi-info', () => openSongDetailsModal(item, { trigger: opts.triggerEl || null }));
          }
          if (
            typeof canOfferSongFix === 'function'
            && typeof openSongFixModal === 'function'
            && canOfferSongFix(item, {
              supportsSongFix: Boolean(ui?.supportsSongFix),
              supportsStreamVersions: Boolean(ui?.supportsStreamVersions),
              isRadio: false,
            })
          ) {
            addItem('fix-song', words.menuFix, 'pi-wrench', () => openSongFixModal(item, { trigger: opts.triggerEl || null }));
          }
        }
      }

      if (canManage) {
        const manageItems = [];
        const addManageItem = (id, label, icon, handler, itemOpts) => {
          manageItems.push([id, label, icon, handler, itemOpts]);
        };
        if (kind === 'song') {
          addManageItem('edit-tags', 'Edit tags & info', 'pi-pencil', () => runInspect('tags'));
          addManageItem('fix-cover', 'Fix cover art', 'pi-image', () => runInspect('cover'));
          addManageItem('lookup', 'Look up metadata', 'pi-search', () => runInspect('lookup'));
          if (opts.selection?.mode !== 'all' && count <= maxEntries) {
            addManageItem('split', 'Split artist', 'pi-merge', () => runSplit());
          }
          if (opts.canSelectMultiple && !isMulti && typeof opts.onSelectRow === 'function') {
            addManageItem('select-multi', 'Select multiple', 'pi-check', () => opts.onSelectRow());
          }
          addManageItem('trash', 'Move to Trash', 'pi-trash', () => runRemove(), { danger: true });
        } else if (kind === 'album') {
          addManageItem('edit-tags', 'Edit album tags', 'pi-pencil', () => runInspect('tags'));
          addManageItem('fix-cover', 'Fix album cover', 'pi-image', () => runInspect('cover'));
          addManageItem('lookup', 'Look up album', 'pi-search', () => runInspect('lookup'));
          if (opts.canSelectMultiple && !isMulti && typeof opts.onSelectRow === 'function') {
            addManageItem('select-multi', 'Select multiple', 'pi-check', () => opts.onSelectRow());
          }
          addManageItem('trash', 'Move album to Trash', 'pi-trash', () => runRemove(), { danger: true });
        } else if (kind === 'artist') {
          if (!isMulti) {
            addManageItem('edit-pic', 'Change artist picture', 'pi-image', () => runInspect('picture'));
          }
          if (opts.canSelectMultiple && !isMulti && typeof opts.onSelectRow === 'function') {
            addManageItem('select-multi', 'Select multiple', 'pi-check', () => opts.onSelectRow());
          }
        }
        if (manageItems.length > 0) {
          rows.push('<div class="menu-sep" role="separator"></div><div class="menu-section-label">Octo library</div>');
          for (let idx = 0; idx < manageItems.length; idx += 1) {
            const [id, label, icon, handler, itemOpts] = manageItems[idx];
            if (itemOpts?.danger && idx > 0) {
              rows.push('<div class="menu-sep" role="separator"></div>');
            }
            addItem(id, label, icon, handler, itemOpts);
          }
        }
      }

      menu.innerHTML = `
        <div class="menu-head" aria-hidden="true">
          ${headArt}
          <span class="menu-head-text">
            <span class="menu-head-name">${esc(headTitle)}</span>
            ${headSub ? `<span class="menu-head-sub">${esc(headSub)}</span>` : ''}
          </span>
        </div>
        <div class="menu-sep" role="separator"></div>
        <div class="item-menu-list">${rows.join('')}</div>`;
      itemMenuState = { actions, triggerEl: opts.triggerEl || null };
      keepMenuPlace(menu, opts.triggerEl, {
        moved: again => {
          itemMenuState.triggerEl = again;
          opts.triggerEl = again;
        },
        lost: () => closeItemContextMenu(),
      });

      menu.classList?.remove?.('is-open', 'is-closing', 'is-up');
      menu.hidden = false;
      const winW = window.innerWidth || 1280;
      const winH = window.innerHeight || 800;
      const pad = 10;
      const docRef = typeof doc !== 'undefined' ? doc : (typeof document !== 'undefined' ? document : null);
      const dockEl = docRef?.querySelector?.('.dock');
      const dockRect = dockEl && typeof dockEl.getBoundingClientRect === 'function' ? dockEl.getBoundingClientRect() : null;
      const bottomReserve = dockRect && dockRect.height > 0 && dockRect.top > 0 && dockRect.top < winH
        ? Math.max(pad, Math.ceil(winH - dockRect.top + 12))
        : pad;
      const menuW = menu.offsetWidth || 256;
      const menuH = menu.offsetHeight || 320;
      const a = opts.anchor || { x: pad, y: pad };
      let rawX;
      let rawY;
      let flippedUp = false;
      if (typeof a.left === 'number' && typeof a.bottom === 'number') {
        rawX = (typeof a.right === 'number' ? a.right : a.left) - menuW;
        if (rawX < pad) rawX = a.left;
        rawY = a.bottom + 6;
        if (rawY + menuH > winH - bottomReserve && typeof a.top === 'number' && (a.top - 6 - menuH) >= pad) {
          rawY = a.top - 6 - menuH;
          flippedUp = true;
        }
      } else {
        rawX = Number(a.x) || pad;
        rawY = Number(a.y) || pad;
      }
      const maxLeft = Math.max(pad, winW - menuW - pad);
      const maxTop = Math.max(pad, winH - menuH - bottomReserve);
      if (!flippedUp && rawY > maxTop) flippedUp = true;
      const left = Math.round(Math.max(pad, Math.min(rawX, maxLeft)));
      const top = Math.round(Math.max(pad, Math.min(rawY, maxTop)));
      menu.style.right = '';
      menu.style.bottom = '';
      menu.style.left = `${left}px`;
      menu.style.top = `${top}px`;
      menu.style.transformOrigin = `${rawX > maxLeft ? 'right' : 'left'} ${flippedUp ? 'bottom' : 'top'}`;
      if (flippedUp) menu.classList?.add?.('is-up');
      else menu.classList?.remove?.('is-up');
      openOverlay(menu);

      const firstItem = menu.querySelector('.menu-item:not([hidden])');
      if (firstItem && typeof firstItem.focus === 'function') firstItem.focus({ preventScroll: true });
    }

    $('item-context-menu')?.addEventListener('click', ev => {
      const btn = ev.target?.closest?.('[data-ctx-action]');
      if (!btn) return;
      ev.stopPropagation();
      const handler = itemMenuState?.actions?.get(btn.dataset.ctxAction);
      closeItemContextMenu();
      if (typeof handler === 'function') handler();
    });

    $('item-context-menu')?.addEventListener('keydown', ev => {
      if (ev.key === 'Tab') {
        closeItemContextMenu();
        return;
      }
      if (ev.key !== 'ArrowDown' && ev.key !== 'ArrowUp' && ev.key !== 'Home' && ev.key !== 'End') return;
      ev.preventDefault();
      const menu = $('item-context-menu');
      const items = Array.from(menu.querySelectorAll('.menu-item')).filter(el => !el.hidden);
      if (!items.length) return;
      const at = items.indexOf(doc.activeElement);
      let next = 0;
      if (ev.key === 'ArrowDown') next = (at + 1) % items.length;
      else if (ev.key === 'ArrowUp') next = (at - 1 + items.length) % items.length;
      else if (ev.key === 'End') next = items.length - 1;
      items[next]?.focus();
    });

    function startQuickRadio(seed, sourceName, isDiscovery = false, similarSeedId = '') {
      if (!seed || !seed.id) return Promise.resolve(null);
      const mix = root.OctoRadioMix;
      const override = isDiscovery && mix
        ? mix.discoveryQuickStartPercent(prefs?.getUser?.().radioDiscoveryPercent ?? 50)
        : null;
      return engine.startSongRadio({
        seed,
        similarSeedId,
        sourceName: sourceName || `${seed.title || 'Song'} radio`,
        overridePercent: override,
        progressive: Boolean(ui.supportsRadioFollowUp),
      }).then(res => {
        if (res?.notice) toast(res.notice);
        return res;
      });
    }

    let radioMixTriggerEl = null;
    let radioMixTriggerSource = '';
    let rmpDragging = false;
    let rmpKeyStepping = false;
    let rmpKeyTimer = null;
    let trackMenuTriggerEl = null;
    let trackMenuSongIdx = -1;
    const RMP_STEP_KEYS = ['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown', 'Home', 'End', 'PageUp', 'PageDown'];

    function getRadioMixTrigger() {
      return (radioMixTriggerSource === 'imm' ? $('imm-radio-mix-pill') : $('queue-radio-mix-pill')) || radioMixTriggerEl;
    }

    function clampPopoverToViewport(el, trigger, widthPx) {
      if (!el || !trigger) return;
      const rect = trigger.getBoundingClientRect();
      const popW = Math.min(widthPx, Math.max(220, window.innerWidth - 24));
      el.style.width = `${popW}px`;
      const left = Math.max(12, Math.min(window.innerWidth - popW - 12, Math.round(rect.right - popW)));
      const estH = el.offsetHeight || 220;
      const belowTop = Math.round(rect.bottom + 8);
      const flippedUp = belowTop + estH > window.innerHeight - 12;
      const top = flippedUp
        ? Math.max(12, Math.round(rect.top - estH - 8))
        : belowTop;
      el.style.left = `${left}px`;
      el.style.top = `${top}px`;
      el.style.transformOrigin = `${rect.right - popW < 12 ? 'left' : 'right'} ${flippedUp ? 'bottom' : 'top'}`;
      if (flippedUp) el.classList?.add?.('is-up');
      else el.classList?.remove?.('is-up');
    }

    function buildRadioMixPopoverShell(pop, mix, rs, pct, differs) {
      pop.dataset.sessionId = String(rs.id);
      pop.innerHTML = `
        <div class="radio-mix-head">
          <div>
            <div class="radio-mix-title" data-rmp-title="1">${esc(rs.sourceName || 'Radio mix')}</div>
            <div class="radio-mix-sub">This radio: <strong data-rmp-val="1">${pct}%</strong></div>
          </div>
          <button type="button" class="icon-btn-sm" data-rmp-close="1" aria-label="Close">
            <svg class="ic"><use href="#pi-close"/></svg>
          </button>
        </div>
        <div class="settings-slider-row">
          <input type="range" class="range-bar" min="0" max="100" step="5" value="${pct}" data-rmp-slider="1" style="--range-pct:${pct}%" aria-label="This radio discovery percentage" />
        </div>
        <div class="radio-mode-pills" role="group" aria-label="Radio discovery presets">
          ${mix.RADIO_DISCOVERY_MODES.map(m => `<button type="button" class="radio-mode-pill${m.percent === pct ? ' active' : ''}" data-rmp-mode="${m.percent}" aria-pressed="${m.percent === pct}">${esc(m.label)} ${m.percent}%</button>`).join('')}
        </div>
        <div class="radio-ratio-copy" data-rmp-ratio="1">${esc(mix.discoveryRatioCopy(pct))}</div>
        <div class="radio-shortfall-notice" role="status" data-rmp-notice="1"${rs.notice ? '' : ' hidden'}>${rs.notice ? esc(rs.notice) : ''}</div>
        <button type="button" class="btn btn-sm radio-save-default-btn" data-rmp-save-default="1"${differs ? '' : ' hidden'}>Save as default (${pct}%)</button>`;
    }

    function renderRadioMixPopoverContent(snap) {
      const pop = $('radio-mix-popover');
      const mix = root.OctoRadioMix;
      const rs = snap && !snap.activeRadio ? snap.radioSession : null;
      if (!pop || !mix || !rs) return;
      const defPct = prefs?.getUser?.().radioDiscoveryPercent ?? 50;
      const pct = rs.effectivePercent ?? defPct;
      const differs = pct !== defPct;
      const sessionKey = String(rs.id);
      const hasShell = Boolean(pop.querySelector('[data-rmp-slider]'));
      if (!hasShell || pop.dataset.sessionId !== sessionKey) {
        clearTimeout(rmpKeyTimer);
        rmpKeyTimer = null;
        rmpKeyStepping = false;
        rmpDragging = false;
        buildRadioMixPopoverShell(pop, mix, rs, pct, differs);
        if (!pop.hidden) clampPopoverToViewport(pop, getRadioMixTrigger(), 320);
        return;
      }

      const titleEl = pop.querySelector('[data-rmp-title]');
      if (titleEl) titleEl.textContent = rs.sourceName || 'Radio mix';

      if (!rmpDragging && !rmpKeyStepping) {
        const slider = pop.querySelector('[data-rmp-slider]');
        if (slider) {
          slider.value = String(pct);
          slider.style.setProperty('--range-pct', `${pct}%`);
        }
        const valEl = pop.querySelector('[data-rmp-val]');
        if (valEl) valEl.textContent = `${pct}%`;
        const ratioEl = pop.querySelector('[data-rmp-ratio]');
        if (ratioEl) ratioEl.textContent = mix.discoveryRatioCopy(pct);
        pop.querySelectorAll('[data-rmp-mode]').forEach(b => {
          const active = Number(b.dataset.rmpMode) === pct;
          b.classList.toggle('active', active);
          b.setAttribute('aria-pressed', String(active));
        });
      }

      let layoutChanged = false;
      const noticeEl = pop.querySelector('[data-rmp-notice]');
      if (noticeEl) {
        const nextNoticeHidden = !rs.notice;
        const nextNoticeText = rs.notice ? String(rs.notice) : '';
        if (noticeEl.hidden !== nextNoticeHidden || noticeEl.textContent !== nextNoticeText) {
          layoutChanged = true;
        }
        noticeEl.hidden = nextNoticeHidden;
        noticeEl.textContent = nextNoticeText;
      }
      const saveBtn = pop.querySelector('[data-rmp-save-default]');
      if (saveBtn) {
        const nextSaveHidden = !differs;
        if (saveBtn.hidden !== nextSaveHidden) layoutChanged = true;
        saveBtn.hidden = nextSaveHidden;
        saveBtn.textContent = `Save as default (${pct}%)`;
      }
      if (layoutChanged && !pop.hidden) {
        clampPopoverToViewport(pop, getRadioMixTrigger(), 320);
      }
    }

    function setRadioMixPopoverOpen(open, trigger = null, source = '') {
      const pop = $('radio-mix-popover');
      if (!pop) return;
      if (open) {
        const snap = engine.getSnapshot();
        if (!snap.radioSession || snap.activeRadio || !ui.supportsRadioDiscovery) return;
        setTrackMenuOpen(false);
        if (typeof closeTrackMenu === 'function') closeTrackMenu();
        if (typeof closeItemContextMenu === 'function') closeItemContextMenu();
        if (typeof setAccountMenuOpen === 'function' && isOverlayActive($('account-menu'))) setAccountMenuOpen(false);
        if (typeof manage !== 'undefined' && manage?.closePop) manage.closePop();
        if (source) radioMixTriggerSource = source;
        radioMixTriggerEl = trigger || getRadioMixTrigger();
        const liveTrigger = getRadioMixTrigger();
        renderRadioMixPopoverContent(snap);
        pop.hidden = false;
        if (ui.backLayers) openBackLayer('radio-mix-popover');
        clampPopoverToViewport(pop, liveTrigger, 320);
        ui.keeper?.hold('radio-mix-popover', { trigger: liveTrigger, moved: again => again.setAttribute('aria-expanded', 'true') });
        if (liveTrigger) liveTrigger.setAttribute('aria-expanded', 'true');
        pop.querySelector('[data-rmp-slider]')?.focus();
      } else {
        clearTimeout(rmpKeyTimer);
        rmpKeyTimer = null;
        rmpKeyStepping = false;
        rmpDragging = false;
        const liveTrigger = getRadioMixTrigger();
        pop.hidden = true;
        ui.keeper?.release('radio-mix-popover');
        ui.backLayers?.closed('radio-mix-popover');
        if (liveTrigger) liveTrigger.setAttribute('aria-expanded', 'false');
        radioMixTriggerSource = '';
      }
    }

    function setTrackMenuOpen(open, trigger = null, songIdx = -1) {
      const menu = $('track-action-menu');
      if (!menu) return;
      if (open && songIdx >= 0 && ui.detailSongs[songIdx]) {
        setRadioMixPopoverOpen(false);
        if (typeof closeTrackMenu === 'function') closeTrackMenu();
        if (typeof closeItemContextMenu === 'function') closeItemContextMenu();
        trackMenuTriggerEl = trigger;
        trackMenuSongIdx = songIdx;
        menu.innerHTML = `
          <button type="button" class="menu-item" role="menuitem" data-tm-action="radio">
            <svg class="ic" aria-hidden="true"><use href="#pi-radio"/></svg><span>Start radio</span>
          </button>
          ${ui.supportsRadioDiscovery ? `
          <button type="button" class="menu-item" role="menuitem" data-tm-action="discoveryRadio">
            <svg class="ic" aria-hidden="true"><use href="#pi-signal"/></svg><span>Discovery radio</span>
          </button>` : ''}
          <div class="menu-sep" role="separator"></div>
          <button type="button" class="menu-item" role="menuitem" data-tm-action="playNext">
            <svg class="ic" aria-hidden="true"><use href="#pi-queue"/></svg><span>Play next</span>
          </button>
          <button type="button" class="menu-item" role="menuitem" data-tm-action="enqueue">
            <svg class="ic" aria-hidden="true"><use href="#pi-plus"/></svg><span>Add to queue</span>
          </button>
          <button type="button" class="menu-item" role="menuitem" data-tm-action="playlist">
            <svg class="ic" aria-hidden="true"><use href="#pi-playlist"/></svg><span>Add to playlist</span>
          </button>`;
        menu.hidden = false;
        if (ui.backLayers) openBackLayer('track-action-menu');
        clampPopoverToViewport(menu, trigger, 232);
        menu.querySelector('.menu-item')?.focus();
      } else {
        menu.hidden = true;
        ui.backLayers?.closed('track-action-menu');
        trackMenuSongIdx = -1;
      }
    }

    $('queue-radio-mix-pill')?.addEventListener('click', ev => {
      ev.stopPropagation();
      const pop = $('radio-mix-popover');
      const opening = pop.hidden || radioMixTriggerSource !== 'queue';
      setRadioMixPopoverOpen(opening, ev.currentTarget, 'queue');
    });

    $('imm-queue-panel')?.addEventListener('click', ev => {
      const pill = ev.target.closest('[data-open-radio-mix="imm"]');
      if (!pill) return;
      ev.stopPropagation();
      const pop = $('radio-mix-popover');
      const opening = pop.hidden || radioMixTriggerSource !== 'imm';
      setRadioMixPopoverOpen(opening, pill, 'imm');
    });

    $('radio-mix-popover')?.addEventListener('click', ev => {
      ev.stopPropagation();
      if (ev.target.closest('[data-rmp-close]')) {
        const liveTrigger = getRadioMixTrigger();
        setRadioMixPopoverOpen(false);
        liveTrigger?.focus({ preventScroll: true });
        return;
      }
      const modeBtn = ev.target.closest('[data-rmp-mode]');
      if (modeBtn) {
        clearTimeout(rmpKeyTimer);
        rmpKeyTimer = null;
        rmpKeyStepping = false;
        rmpDragging = false;
        const pct = Number(modeBtn.dataset.rmpMode);
        engine.retuneRadioSession(pct).then(res => { if (res?.notice) toast(res.notice); });
        return;
      }
      if (ev.target.closest('[data-rmp-save-default]')) {
        const saved = engine.saveRadioSessionAsDefault();
        if (saved !== null) {
          toast(`Saved ${saved}% as default radio discovery.`);
          $('radio-mix-popover')?.querySelector('[data-rmp-slider]')?.focus();
        }
      }
    });

    $('radio-mix-popover')?.addEventListener('pointerdown', ev => {
      if (!ev.target.closest('[data-rmp-slider]')) return;
      rmpDragging = true;
      if (rmpKeyStepping || rmpKeyTimer) {
        clearTimeout(rmpKeyTimer);
        rmpKeyTimer = null;
        rmpKeyStepping = false;
      }
    });

    const clearRmpDrag = () => { rmpDragging = false; };
    window.addEventListener('pointerup', clearRmpDrag);
    window.addEventListener('pointercancel', clearRmpDrag);

    $('radio-mix-popover')?.addEventListener('keydown', ev => {
      const slider = ev.target.closest('[data-rmp-slider]');
      if (!slider || !root.OctoRadioMix) return;
      if (ev.metaKey || ev.ctrlKey || ev.altKey) return;
      if (!RMP_STEP_KEYS.includes(ev.key)) return;
      rmpKeyStepping = true;
      clearTimeout(rmpKeyTimer);
      rmpKeyTimer = setTimeout(() => {
        rmpKeyTimer = null;
        rmpKeyStepping = false;
        const pop = $('radio-mix-popover');
        if (!pop || pop.hidden) return;
        const pct = root.OctoRadioMix.snapDiscoveryPercent(slider.value);
        engine.retuneRadioSession(pct).then(res => { if (res?.notice) toast(res.notice); });
      }, 250);
    });

    $('radio-mix-popover')?.addEventListener('input', ev => {
      const slider = ev.target.closest('[data-rmp-slider]');
      if (!slider || !root.OctoRadioMix) return;
      const pct = root.OctoRadioMix.snapDiscoveryPercent(slider.value);
      slider.style.setProperty('--range-pct', `${pct}%`);
      const pop = $('radio-mix-popover');
      const valEl = pop.querySelector('[data-rmp-val]');
      if (valEl) valEl.textContent = `${pct}%`;
      const ratioEl = pop.querySelector('[data-rmp-ratio]');
      if (ratioEl) ratioEl.textContent = root.OctoRadioMix.discoveryRatioCopy(pct);
      pop.querySelectorAll('[data-rmp-mode]').forEach(b => {
        const active = Number(b.dataset.rmpMode) === pct;
        b.classList.toggle('active', active);
        b.setAttribute('aria-pressed', String(active));
      });
    });

    $('radio-mix-popover')?.addEventListener('change', ev => {
      const slider = ev.target.closest('[data-rmp-slider]');
      if (!slider || !root.OctoRadioMix) return;
      if (rmpKeyStepping) return;
      rmpDragging = false;
      const pct = root.OctoRadioMix.snapDiscoveryPercent(slider.value);
      engine.retuneRadioSession(pct).then(res => { if (res?.notice) toast(res.notice); });
    });

    $('track-action-menu')?.addEventListener('click', ev => {
      ev.stopPropagation();
      const item = ev.target.closest('[data-tm-action]');
      if (!item) return;
      const song = ui.detailSongs[trackMenuSongIdx];
      const action = item.dataset.tmAction;
      setTrackMenuOpen(false);
      if (!song) return;
      if (action === 'radio' || action === 'discoveryRadio') {
        startQuickRadio(song, `${song.title} radio`, action === 'discoveryRadio');
      } else if (action === 'playNext') {
        engine.playNext(song);
        toast(`Playing "${song.title}" next${onDevice()}`, 'info', queueNote({ track: song }));
      } else if (action === 'enqueue') {
        engine.enqueue([song]);
        toast(`Added "${song.title}" to queue${onDevice()}`, 'info', queueNote({ track: song }));
      } else if (action === 'playlist') {
        openAddToPlaylistModal(song.id);
      }
    });

    const SIDEBAR_RAIL_KEY = 'octo_player_sidebar_rail';
    const SIDEBAR_GROUPS_KEY = 'octo_player_sidebar_groups';

    function readSidebarRailPref() {
      try {
        const raw = window.localStorage?.getItem(SIDEBAR_RAIL_KEY);
        if (raw === '1') return true;
        if (raw === '0') return false;
      } catch {}
      return null;
    }

    function applySidebarRail(isRail, persist = false) {
      const rail = Boolean(isRail);
      doc.body.classList.toggle('sidebar-rail', rail);
      const btn = $('btn-sidebar-rail');
      if (btn) {
        btn.setAttribute('aria-pressed', String(rail));
        const label = rail ? 'Expand sidebar' : 'Collapse sidebar';
        btn.setAttribute('aria-label', label);
        btn.title = label;
      }
      if (persist) {
        try { window.localStorage?.setItem(SIDEBAR_RAIL_KEY, rail ? '1' : '0'); } catch {}
      }
      window.requestAnimationFrame?.(() => syncNavThumb(true));
    }

    function syncResponsiveSidebarRail() {
      const saved = readSidebarRailPref();
      if (saved !== null) {
        applySidebarRail(saved, false);
        return;
      }
      const w = window.innerWidth || 1280;
      applySidebarRail(w > 768 && w <= 1023, false);
    }

    function loadFoldedGroups() {
      try {
        const parsed = JSON.parse(window.localStorage?.getItem(SIDEBAR_GROUPS_KEY) || '[]');
        return new Set(Array.isArray(parsed) ? parsed.filter(v => typeof v === 'string') : []);
      } catch {
        return new Set();
      }
    }

    function saveFoldedGroups(set) {
      try {
        window.localStorage?.setItem(SIDEBAR_GROUPS_KEY, JSON.stringify(Array.from(set)));
      } catch {}
    }

    const foldedGroups = loadFoldedGroups();
    doc.querySelectorAll('.nav-group[data-nav-group]').forEach(groupEl => {
      const key = groupEl.dataset.navGroup;
      const isFolded = foldedGroups.has(key);
      groupEl.classList.toggle('is-folded', isFolded);
      const head = groupEl.querySelector('[data-toggle-group]');
      if (head) head.setAttribute('aria-expanded', String(!isFolded));
    });
    syncResponsiveSidebarRail();

    $('btn-sidebar-rail')?.addEventListener('click', () => {
      applySidebarRail(!doc.body.classList.contains('sidebar-rail'), true);
    });

    $('sidebar-brand-home')?.addEventListener('click', () => navigateRoute({ name: 'home' }));

    function focusGlobalSearch() {
      const mobileView = (window.innerWidth || 1280) <= 768;
      if (mobileView && $('mobile-search')) {
        $('mobile-search').focus();
        return;
      }
      if (doc.body.classList.contains('sidebar-rail')) {
        applySidebarRail(false, false);
      }
      $('global-search')?.focus();
    }

    const cmdPalette = {
      query: '',
      activeIdx: 0,
      items: [],
      reqSeq: 0,
      timer: null,
      remote: null,
      searching: false,
      searchError: '',
      returnFocus: null,
    };

    function isCommandPaletteOpen() {
      return isOverlayActive($('command-palette'));
    }

    function canOpenCommandPalette() {
      return !$('app-shell')?.hidden
        && Boolean($('auth-screen')?.hidden)
        && !isOverlayActive($('modal-backdrop'))
        && !manage?.isSheetOpen?.();
    }

    function collectCommandPaletteContext() {
      const caps = capabilities?.current ? capabilities.current() : null;
      const octoAdmin = Boolean(caps?.state === 'ok' && caps?.octoMode && caps?.canManage);
      const cachedAlbums = [];
      if (viewCache.albums instanceof Map) {
        for (const entry of viewCache.albums.values()) {
          if (Array.isArray(entry?.albums)) cachedAlbums.push(...entry.albums);
        }
      }
      return {
        isAdmin: Boolean(ui.userProfile && ui.userProfile.adminRole !== false),
        octoAdmin,
        hasWanted: Boolean(caps?.state === 'ok' && caps?.hasWanted === true),
        currentTheme: doc.documentElement?.dataset?.theme || 'dark',
        playlists: ui.playlists || [],
        songs: [
          ...(Array.isArray(ui.detailSongs) ? ui.detailSongs : []),
          ...(Array.isArray(viewCache.songs?.songs) ? viewCache.songs.songs : []),
          ...Array.from(ui.stageTracks?.values?.() || []),
        ],
        albums: [
          ...(Array.isArray(ui.albumsLoaded) ? ui.albumsLoaded : []),
          ...Array.from(ui.stageAlbums?.values?.() || []),
          ...cachedAlbums,
        ],
        artists: [
          ...(Array.isArray(viewCache.artists?.artists) ? viewCache.artists.artists : []),
          ...Array.from(ui.stageArtists?.values?.() || []),
        ],
        remote: cmdPalette.remote,
      };
    }

    function syncCommandPaletteActiveDom() {
      const list = $('cmd-palette-list');
      const input = $('cmd-palette-input');
      if (!list) return;
      const rows = list.querySelectorAll('.cmd-palette-item');
      let activeEl = null;
      rows.forEach((el, idx) => {
        const on = idx === cmdPalette.activeIdx;
        el.classList.toggle('is-active', on);
        el.setAttribute('aria-selected', String(on));
        if (on) activeEl = el;
      });
      if (input) {
        if (activeEl?.id) input.setAttribute('aria-activedescendant', activeEl.id);
        else input.removeAttribute('aria-activedescendant');
      }
      if (activeEl && typeof activeEl.scrollIntoView === 'function') {
        activeEl.scrollIntoView({ block: 'nearest' });
      }
    }

    function renderCommandPalette({ preserveActiveId = '' } = {}) {
      const list = $('cmd-palette-list');
      if (!list) return;
      const { groups, items } = buildCommandPaletteItems(cmdPalette.query, collectCommandPaletteContext());
      cmdPalette.items = items;
      if (!items.length) {
        cmdPalette.activeIdx = -1;
        if (cmdPalette.searching) {
          list.innerHTML = '<div class="cmd-palette-empty" role="status" aria-live="polite">Searching library...</div>';
        } else if (cmdPalette.searchError) {
          list.innerHTML = `<div class="cmd-palette-empty is-error" role="alert">${esc(cmdPalette.searchError)}</div>`;
        } else {
          list.innerHTML = `<div class="cmd-palette-empty">No matches for "${esc(cmdPalette.query)}".</div>`;
        }
        $('cmd-palette-input')?.removeAttribute('aria-activedescendant');
        return;
      }
      if (preserveActiveId) {
        const found = items.findIndex(it => it.id === preserveActiveId);
        cmdPalette.activeIdx = found >= 0 ? found : 0;
      } else if (cmdPalette.activeIdx < 0 || cmdPalette.activeIdx >= items.length) {
        cmdPalette.activeIdx = 0;
      }
      let flatIdx = 0;
      const html = groups.map(group => {
        const rows = group.items.map(it => {
          const idx = flatIdx;
          flatIdx += 1;
          const active = idx === cmdPalette.activeIdx;
          const artUrl = it.coverArt && typeof client?.coverArtUrl === 'function' ? client.coverArtUrl(it.coverArt, 80) : '';
          const fallbackIcon = it.icon || 'pi-search';
          const iconHtml = artUrl
            ? `<img src="${esc(artUrl)}" alt="" loading="lazy" decoding="async" data-fallback-icon="${esc(fallbackIcon)}" />`
            : `<svg class="ic" aria-hidden="true"><use href="#${esc(fallbackIcon)}"/></svg>`;
          return `<button type="button" class="cmd-palette-item${active ? ' is-active' : ''}" id="cmd-opt-${idx}" role="option" aria-selected="${active}" data-cmd-idx="${idx}">
            <span class="cmd-palette-item-icon${it.roundIcon ? ' is-round' : ''}" aria-hidden="true">${iconHtml}</span>
            <span class="cmd-palette-item-copy">
              <span class="cmd-palette-item-title">${esc(it.title)}</span>
              ${it.subtitle ? `<span class="cmd-palette-item-sub">${esc(it.subtitle)}</span>` : ''}
            </span>
            ${it.tag ? `<span class="cmd-palette-item-tag">${esc(it.tag)}</span>` : ''}
          </button>`;
        }).join('');
        return `<div class="cmd-palette-group-label" role="presentation">${esc(group.label)}</div>${rows}`;
      }).join('');
      list.innerHTML = html;
      syncCommandPaletteActiveDom();
    }

    function closeCommandPalette({ restoreFocus = true } = {}) {
      const bd = $('command-palette');
      if (!bd) return;
      cmdPalette.reqSeq += 1;
      cmdPalette.searching = false;
      cmdPalette.searchError = '';
      if (cmdPalette.timer !== null) {
        clearTimeout(cmdPalette.timer);
        cmdPalette.timer = null;
      }
      const trigger = cmdPalette.returnFocus;
      cmdPalette.returnFocus = null;
      if (!isOverlayActive(bd)) return;
      closeOverlay(bd, 160, syncOverlayScrollLock);
      syncOverlayScrollLock();
      if (restoreFocus && trigger && typeof trigger.focus === 'function') {
        try { trigger.focus({ preventScroll: true }); } catch {}
      }
    }

    function openCommandPalette() {
      const bd = $('command-palette');
      if (!bd || !canOpenCommandPalette()) return;
      if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
      if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
      if (typeof closeTrackMenu === 'function') closeTrackMenu();
      if (typeof closeItemContextMenu === 'function') closeItemContextMenu();
      if (typeof ui.closeSongsFilterMenu === 'function') ui.closeSongsFilterMenu();
      if (isOverlayActive($('account-menu'))) setAccountMenuOpen(false);
      if (typeof manage !== 'undefined' && manage?.closePop) manage.closePop();
      cmdPalette.returnFocus = doc.activeElement;
      cmdPalette.query = '';
      cmdPalette.remote = null;
      cmdPalette.searching = false;
      cmdPalette.searchError = '';
      cmdPalette.activeIdx = 0;
      cmdPalette.reqSeq += 1;
      if (cmdPalette.timer !== null) {
        clearTimeout(cmdPalette.timer);
        cmdPalette.timer = null;
      }
      const input = $('cmd-palette-input');
      if (input) input.value = '';
      renderCommandPalette();
      openOverlay(bd);
      syncOverlayScrollLock();
      if (input && typeof input.focus === 'function') input.focus();
    }

    function toggleCommandPalette() {
      if (isCommandPaletteOpen()) closeCommandPalette({ restoreFocus: true });
      else openCommandPalette();
    }

    function executeCommandPaletteItem(item) {
      if (!item) return;
      closeCommandPalette({ restoreFocus: false });
      const dismissOverlaysForNav = () => {
        if (isOverlayActive($('immersive-view'))) setImmersiveOpen(false);
        if (isOverlayActive($('queue-drawer-backdrop'))) toggleQueueDrawer(false);
      };
      if (item.kind === 'action') {
        if (item.route) {
          dismissOverlaysForNav();
          navigateRoute({ name: item.route });
        } else if (item.action === 'shuffle') {
          triggerQuickShuffle();
        } else if (item.action === 'settings') {
          dismissOverlaysForNav();
          openSettingsModal('playback');
        } else if (item.action === 'theme' && item.value) {
          if (prefs?.setDevice) prefs.setDevice({ theme: item.value });
          else applyAppearancePrefs({ theme: item.value });
          const label = item.value === 'oled' ? 'OLED' : (item.value === 'daylight' ? 'Daylight' : 'Dark');
          toast(`Switched theme to ${label}.`);
        } else if (item.action === 'admin') {
          window.location.href = adminHref();
        }
        return;
      }
      if (item.kind === 'playlist' && item.payload?.id) {
        dismissOverlaysForNav();
        navigateRoute({ name: 'playlist', id: String(item.payload.id) });
      } else if (item.kind === 'album' && item.payload?.id) {
        dismissOverlaysForNav();
        navigateRoute({ name: 'album', id: String(item.payload.id) });
      } else if (item.kind === 'artist' && item.payload?.id) {
        dismissOverlaysForNav();
        navigateRoute({ name: 'artist', id: String(item.payload.id) });
      } else if (item.kind === 'song' && item.payload) {
        playTracksWithUndo([item.payload], 0);
      }
    }

    $('command-palette')?.addEventListener('mousedown', ev => {
      const target = ev.target;
      if (!target || target === $('command-palette')) return;
      if (target === $('cmd-palette-input') || target.closest?.('#cmd-palette-input')) return;
      const list = $('cmd-palette-list');
      if (list && target === list && typeof list.getBoundingClientRect === 'function' && Number.isFinite(ev.clientX)) {
        const rect = list.getBoundingClientRect();
        if (list.clientWidth > 0 && ev.clientX >= rect.left + list.clientWidth) return;
      }
      if (target.closest?.('.cmd-palette-card')) {
        ev.preventDefault();
      }
    });

    $('command-palette')?.addEventListener('click', ev => {
      if (ev.target === $('command-palette')) {
        closeCommandPalette({ restoreFocus: true });
      }
    });

    $('cmd-palette-input')?.addEventListener('input', ev => {
      const nextQ = String(ev.target.value || '');
      if (cmdPalette.timer !== null) {
        clearTimeout(cmdPalette.timer);
        cmdPalette.timer = null;
      }
      const trimmed = nextQ.trim();
      const seq = ++cmdPalette.reqSeq;
      const willSearch = Boolean(trimmed && client.isSignedIn());
      cmdPalette.query = nextQ;
      cmdPalette.remote = null;
      cmdPalette.searchError = '';
      cmdPalette.searching = willSearch;
      cmdPalette.activeIdx = 0;
      renderCommandPalette();
      if (!willSearch) return;
      cmdPalette.timer = setTimeout(async () => {
        cmdPalette.timer = null;
        try {
          const res = await client.search3(trimmed, { songCount: 6, albumCount: 4, artistCount: 4 });
          if (seq !== cmdPalette.reqSeq || !isCommandPaletteOpen()) return;
          const prevId = cmdPalette.items[cmdPalette.activeIdx]?.id || '';
          cmdPalette.searching = false;
          cmdPalette.searchError = '';
          cmdPalette.remote = {
            songs: Array.isArray(res?.songs) ? res.songs : [],
            albums: Array.isArray(res?.albums) ? res.albums : [],
            artists: Array.isArray(res?.artists) ? res.artists : [],
          };
          renderCommandPalette({ preserveActiveId: prevId });
        } catch (err) {
          if (seq !== cmdPalette.reqSeq || !isCommandPaletteOpen()) return;
          cmdPalette.searching = false;
          const msg = String(err?.message || '').trim();
          cmdPalette.searchError = msg ? `Could not search library: ${msg}` : 'Could not search library right now.';
          renderCommandPalette();
        }
      }, 160);
    });

    $('cmd-palette-list')?.addEventListener('error', ev => {
      const img = ev.target;
      if (!img || String(img.tagName || '').toUpperCase() !== 'IMG') return;
      const box = img.parentElement || img.closest?.('.cmd-palette-item-icon');
      if (!box) return;
      const iconId = img.dataset?.fallbackIcon || 'pi-note';
      box.innerHTML = `<svg class="ic" aria-hidden="true"><use href="#${esc(iconId)}"/></svg>`;
    }, true);

    $('cmd-palette-list')?.addEventListener('mousemove', ev => {
      const row = ev.target?.closest?.('[data-cmd-idx]');
      if (!row) return;
      const idx = Number(row.dataset.cmdIdx);
      if (Number.isFinite(idx) && idx !== cmdPalette.activeIdx) {
        cmdPalette.activeIdx = idx;
        syncCommandPaletteActiveDom();
      }
    });

    $('cmd-palette-list')?.addEventListener('click', ev => {
      const row = ev.target?.closest?.('[data-cmd-idx]');
      if (!row) return;
      const idx = Number(row.dataset.cmdIdx);
      if (Number.isFinite(idx) && cmdPalette.items[idx]) {
        executeCommandPaletteItem(cmdPalette.items[idx]);
      }
    });

    $('btn-sidebar-search-rail')?.addEventListener('click', () => openCommandPalette());
    $('btn-cmd-palette-hint')?.addEventListener('click', ev => {
      ev.stopPropagation();
      openCommandPalette();
    });

    doc.querySelectorAll('[data-toggle-group]').forEach(btn => {
      btn.addEventListener('click', () => {
        const key = btn.dataset.toggleGroup;
        const groupEl = btn.closest('.nav-group');
        if (!groupEl || !key) return;
        const nextFolded = !groupEl.classList.contains('is-folded');
        groupEl.classList.toggle('is-folded', nextFolded);
        btn.setAttribute('aria-expanded', String(!nextFolded));
        if (nextFolded) foldedGroups.add(key);
        else foldedGroups.delete(key);
        saveFoldedGroups(foldedGroups);
        syncNavThumb(true);
      });
    });

    $('btn-nav-back')?.addEventListener('click', () => navigateBack('home'));
    $('btn-nav-forward')?.addEventListener('click', () => navigateForward());

    window.addEventListener('resize', () => {
      if (isOverlayActive($('account-menu'))) setAccountMenuOpen(false);
      if (isItemContextMenuOpen()) closeItemContextMenu();
      if (typeof isTrackMenuOpen === 'function' && isTrackMenuOpen()) closeTrackMenu();
      if ($('radio-mix-popover') && !$('radio-mix-popover').hidden) clampPopoverToViewport($('radio-mix-popover'), getRadioMixTrigger(), 320);
      if ($('track-action-menu') && !$('track-action-menu').hidden) setTrackMenuOpen(false);
      if (typeof connectUi !== 'undefined' && connectUi?.close) connectUi.close({ restoreFocus: false });
      syncResponsiveSidebarRail();
      syncNavThumb(true);
      syncImmTabThumb(true);
      syncQueueTabThumb(true);
    });

    $('btn-topbar-settings')?.addEventListener('click', () => openSettingsModal('playback'));
    $('btn-open-settings')?.addEventListener('click', () => openSettingsModal('playback'));
    $('btn-open-apps')?.addEventListener('click', () => openSettingsModal('apps'));
    $('btn-open-shortcuts')?.addEventListener('click', () => openSettingsModal('shortcuts'));
    $('btn-sign-out')?.addEventListener('click', signOutUser);
    $('btn-mobile-more')?.addEventListener('click', openMobileMoreModal);

    // The top bar gains its glass only once the page has scrolled under it
    const syncScrolled = () => {
      doc.body.classList.toggle('is-scrolled', window.scrollY > 4);
      if (ui.keeper?.stays()) return;
      if (isItemContextMenuOpen()) closeItemContextMenu();
      if (typeof isTrackMenuOpen === 'function' && isTrackMenuOpen()) closeTrackMenu();
      if ($('track-action-menu') && !$('track-action-menu').hidden) setTrackMenuOpen(false);
    };
    window.addEventListener('scroll', syncScrolled, { passive: true });
    syncScrolled();

    // Page titles fit their line after every render and on resize
    if (typeof MutationObserver === 'function' && $('main-stage')) {
      new MutationObserver(() => {
        window.requestAnimationFrame(() => fitTitles($('main-stage')));
      }).observe($('main-stage'), { childList: true });
    }
    let fitTimer = null;
    window.addEventListener('resize', () => {
      clearTimeout(fitTimer);
      fitTimer = setTimeout(() => fitTitles(doc), 120);
    });

    const SIDEBAR_ROUTES = new Set(['home', 'songs', 'albums', 'artists', 'genres', 'playlists', 'favorites', 'recent', 'explore', 'attention', 'trash', 'wanted']);
    doc.querySelectorAll('.nav-item, .mobile-tab').forEach(btn => {
      btn.addEventListener('click', () => {
        const v = btn.dataset.view;
        if (SIDEBAR_ROUTES.has(v)) navigateRoute({ name: v });
      });
    });

    $('sidebar-new-playlist')?.addEventListener('click', () => openCreatePlaylistModal());
    $('sidebar-playlist-list')?.addEventListener('click', ev => {
      const btn = ev.target.closest('[data-open-playlist]');
      if (btn) navigateRoute({ name: 'playlist', id: btn.dataset.openPlaylist });
    });

    function handleSearchValue(rawVal, sourceId) {
      const q = String(rawVal || '').trim();
      if (sourceId !== 'global-search' && $('global-search')) $('global-search').value = rawVal;
      if (sourceId !== 'mobile-search' && $('mobile-search')) $('mobile-search').value = rawVal;
      if ($('search-clear')) $('search-clear').hidden = !q;
      if ($('mobile-search-clear')) $('mobile-search-clear').hidden = !q;
      if (ui.searchTimer) clearTimeout(ui.searchTimer);
      if (!q) {
        if (ui.view === 'search') navigateRoute({ name: 'home' });
        return;
      }
      ui.searchTimer = setTimeout(() => navigateRoute({ name: 'search', q }), 220);
    }

    $('global-search')?.addEventListener('input', ev => handleSearchValue(ev.target.value, 'global-search'));
    $('mobile-search')?.addEventListener('input', ev => handleSearchValue(ev.target.value, 'mobile-search'));
    $('search-clear')?.addEventListener('click', () => handleSearchValue('', 'clear'));
    $('mobile-search-clear')?.addEventListener('click', () => handleSearchValue('', 'clear'));

    // Quick shuffle library
    $('btn-quick-shuffle')?.addEventListener('click', triggerQuickShuffle);

    // Library's tab select on phones
    $('main-stage')?.addEventListener('change', ev => {
      const select = ev.target.closest?.('[data-lib-select]');
      if (!select) return;
      const v = select.value;
      if (v === 'songs' || v === 'albums' || v === 'artists' || v === 'playlists' || MANAGE_ONLY.has(v)) navigateRoute({ name: v });
    });

    // Stage click delegation
    $('main-stage')?.addEventListener('click', async ev => {
      if (ev.target.closest('[data-action="quick-shuffle"]')) {
        triggerQuickShuffle();
        return;
      }
      if (ev.target.closest('[data-dismiss-upgrade]')) {
        try { window.localStorage?.setItem(PLAYER_UPGRADE_DISMISS_KEY, '1'); } catch (_) {}
        const slot = $('octo-upgrade-slot');
        if (slot) {
          slot.innerHTML = '';
          slot.hidden = true;
        }
        return;
      }
      if (ev.target.closest('[data-dismiss-octo-tools]')) {
        try { window.localStorage?.setItem(OCTO_TOOLS_HINT_DISMISS_KEY, '1'); } catch (_) {}
        const slot = $('octo-upgrade-slot');
        if (slot) {
          slot.innerHTML = '';
          slot.hidden = true;
        }
        return;
      }
      const editAlbumTags = ev.target.closest('[data-edit-album-tags]');
      if (editAlbumTags) {
        const id = editAlbumTags.dataset.editAlbumTags;
        const albumObj = (ui.detailAlbum && String(ui.detailAlbum.id) === String(id)) ? ui.detailAlbum : { id };
        if (manage?.openInspector && manage?.buildSingleTarget) {
          const target = manage.buildSingleTarget('album', albumObj);
          if (target) manage.openInspector({ ...target, focus: 'tags' });
        }
        return;
      }
      const editAlbumCover = ev.target.closest('[data-edit-album-cover]');
      if (editAlbumCover) {
        const id = editAlbumCover.dataset.editAlbumCover;
        const albumObj = (ui.detailAlbum && String(ui.detailAlbum.id) === String(id)) ? ui.detailAlbum : { id };
        if (manage?.openInspector && manage?.buildSingleTarget) {
          const target = manage.buildSingleTarget('album', albumObj);
          if (target) manage.openInspector({ ...target, focus: 'cover' });
        }
        return;
      }
      const editArtistPic = ev.target.closest('[data-edit-artist-pic]');
      if (editArtistPic) {
        const id = editArtistPic.dataset.editArtistPic;
        const artistObj = (ui.detailArtist && String(ui.detailArtist.id) === String(id)) ? ui.detailArtist : { id };
        if (manage?.openInspector && manage?.buildSingleTarget) {
          const target = manage.buildSingleTarget('artist', artistObj);
          if (target) manage.openInspector({ ...target, focus: 'picture' });
        }
        return;
      }
      const libTab = ev.target.closest('[data-lib-view]');
      if (libTab) {
        const v = libTab.dataset.libView;
        if (v === 'songs' || v === 'albums' || v === 'artists' || v === 'playlists' || MANAGE_ONLY.has(v)) navigateRoute({ name: v });
        return;
      }
      // Try again reads the profile again too: a profile that timed out is never reused
      if (ev.target.closest('[data-caps-retry]')) {
        const route = parseRouteHash(window.location.hash);
        loadCapabilities(true);
        openRoute(route, { updateHash: false });
        return;
      }
      if (ev.target.closest('[data-caps-switch]')) {
        signOutUser();
        return;
      }
      const carBtn = ev.target.closest('[data-carousel-dir]');
      if (carBtn) {
        const track = carBtn.closest('.carousel-wrap')?.querySelector('.carousel-track');
        if (track) {
          const dir = Number(carBtn.dataset.carouselDir) || 1;
          track.scrollBy({ left: dir * 540, behavior: 'smooth' });
        }
        return;
      }

      if (ev.target.closest('#btn-load-more-albums')) {
        showAlbums(ui.albumSort, { updateHash: false, append: true });
        return;
      }

      const addAlbumBtn = ev.target.closest('[data-add-library-album]');
      if (addAlbumBtn) {
        ev.stopPropagation();
        const rawMissing = String(addAlbumBtn.dataset.addLibraryMissingTracks || '').trim();
        if (rawMissing) {
          const missingIds = rawMissing.split(',').map(s => s.trim()).filter(Boolean);
          requestAddTracksForAlbum(
            addAlbumBtn.dataset.addLibraryAlbum,
            missingIds,
            addAlbumBtn.dataset.albumName || '',
            addAlbumBtn.dataset.albumArtist || '',
          );
        } else {
          requestAddAlbum(
            addAlbumBtn.dataset.addLibraryAlbum,
            addAlbumBtn.dataset.albumName || '',
            addAlbumBtn.dataset.albumArtist || '',
          );
        }
        return;
      }
      const cardMenuBtn = ev.target.closest('[data-card-menu]');
      if (cardMenuBtn) {
        ev.stopPropagation();
        const kind = cardMenuBtn.dataset.cardMenu === 'artist' ? 'artist' : 'album';
        const id = cardMenuBtn.dataset.cardId || '';
        const cardEl = cardMenuBtn.closest('.album-card, .artist-card');
        const item = kind === 'artist'
          ? (ui.stageArtists?.get(String(id)) || {
            id,
            name: cardEl?.querySelector('.album-card-title')?.textContent?.trim() || 'Artist',
          })
          : (ui.stageAlbums?.get(String(id)) || {
            id,
            name: cardEl?.querySelector('.album-card-title')?.textContent?.trim() || 'Album',
            artist: cardEl?.querySelector('.album-card-sub')?.textContent?.trim() || '',
          });
        const rect = typeof cardMenuBtn.getBoundingClientRect === 'function'
          ? cardMenuBtn.getBoundingClientRect()
          : { x: ev.clientX || 0, y: ev.clientY || 0 };
        openItemContextMenu({ kind, item, anchor: rect, triggerEl: cardMenuBtn });
        return;
      }
      const playArtist = ev.target.closest('[data-play-artist]');
      if (playArtist) {
        ev.stopPropagation();
        const artistId = playArtist.dataset.playArtist;
        const artist = ui.stageArtists?.get(String(artistId)) || { id: artistId };
        playManagedItems('artist', [artist]);
        return;
      }
      const playAlbum = ev.target.closest('[data-play-album]');
      if (playAlbum) {
        ev.stopPropagation();
        try {
          const album = await client.getAlbum(playAlbum.dataset.playAlbum);
          if (album?.song?.length) playTracksWithUndo(album.song, 0);
        } catch (err) { toast(err.message, 'error'); }
        return;
      }
      const openAlbum = ev.target.closest('[data-open-album]');
      if (openAlbum) { navigateRoute({ name: 'album', id: openAlbum.dataset.openAlbum }); return; }

      const openArtist = ev.target.closest('[data-open-artist]');
      if (openArtist) { navigateRoute({ name: 'artist', id: openArtist.dataset.openArtist }); return; }

      const openPl = ev.target.closest('[data-open-playlist]');
      if (openPl) { navigateRoute({ name: 'playlist', id: openPl.dataset.openPlaylist }); return; }

      const openGenre = ev.target.closest('[data-open-genre]');
      if (openGenre) { navigateRoute({ name: 'genre', genre: openGenre.dataset.openGenre }); return; }

      const openAlbumsSort = ev.target.closest('[data-open-albums-sort]');
      if (openAlbumsSort) { navigateRoute({ name: 'albums', sort: openAlbumsSort.dataset.openAlbumsSort }); return; }

      const albumSort = ev.target.closest('[data-album-sort]');
      if (albumSort) { navigateRoute({ name: 'albums', sort: albumSort.dataset.albumSort }); return; }

      const favTab = ev.target.closest('[data-fav-tab]');
      if (favTab) { navigateRoute({ name: 'favorites', tab: favTab.dataset.favTab }); return; }

      const goBack = ev.target.closest('[data-go-back]');
      if (goBack) {
        navigateBack(goBack.dataset.goBack);
        return;
      }

      if (ev.target.closest('#btn-create-playlist')) { openCreatePlaylistModal(); return; }

      const playDetail = ev.target.closest('[data-play-detail]');
      if (playDetail && ui.detailSongs.length) {
        const startIdx = Number(playDetail.dataset.playDetail) || 0;
        const queueSlice = ui.detailSongs.length > SONGS_QUEUE_CAP ? ui.detailSongs.slice(0, SONGS_QUEUE_CAP) : ui.detailSongs;
        playTracksWithUndo(queueSlice, Math.min(startIdx, queueSlice.length - 1));
        return;
      }
      if (ev.target.closest('[data-shuffle-detail]') && ui.detailSongs.length) {
        const order = root.OctoPlayerEngine.shuffledOrder(ui.detailSongs.length, -1);
        const picked = (order.length > SONGS_QUEUE_CAP ? order.slice(0, SONGS_QUEUE_CAP) : order).map(i => ui.detailSongs[i]);
        playTracksWithUndo(picked, 0);
        return;
      }
      if (ev.target.closest('[data-enqueue-detail]') && ui.detailSongs.length) {
        const slice = ui.detailSongs.length > SONGS_QUEUE_CAP ? ui.detailSongs.slice(0, SONGS_QUEUE_CAP) : ui.detailSongs;
        engine.enqueue(slice);
        toast(`Added ${slice.length} tracks to queue${onDevice()}`, 'info', queueNote());
        return;
      }
      const albumRadioBtn = ev.target.closest('[data-album-radio], [data-album-discovery-radio]');
      if (albumRadioBtn && ui.detailSongs.length) {
        const isDiscovery = albumRadioBtn.hasAttribute('data-album-discovery-radio');
        const label = albumRadioBtn.dataset.albumDiscoveryRadio || albumRadioBtn.dataset.albumRadio || 'Album';
        startQuickRadio(ui.detailSongs[0], `${label} radio`, isDiscovery);
        return;
      }
      const artistRadioBtn = ev.target.closest('[data-artist-radio], [data-artist-discovery-radio]');
      if (artistRadioBtn) {
        const isDiscovery = artistRadioBtn.hasAttribute('data-artist-discovery-radio');
        const firstAlbumId = artistRadioBtn.dataset.artistDiscoveryRadio || artistRadioBtn.dataset.artistRadio || '';
        const artistId = artistRadioBtn.dataset.artistId || '';
        const artistName = artistRadioBtn.dataset.artistName || 'Artist';
        if (firstAlbumId) {
          try {
            const alb = await client.getAlbum(firstAlbumId);
            const seed = (alb?.song || [])[0];
            if (seed) {
              startQuickRadio(seed, `${artistName} radio`, isDiscovery, artistId);
            } else {
              toast('No songs found to start radio.', 'error');
            }
          } catch (err) {
            toast(err.message || 'Could not start artist radio.', 'error');
          }
        }
        return;
      }
      const pageMore = ev.target.closest('[data-page-more]');
      if (pageMore) {
        ev.stopPropagation();
        if (isTrackMenuOpen() && trackMenuState?.triggerEl === pageMore) closeTrackMenu({ restoreFocus: true });
        else openPageMenu(pageMore);
        return;
      }
      const detailHeart = ev.target.closest('[data-detail-heart]');
      if (detailHeart) {
        const kind = detailHeart.dataset.detailHeart;
        const item = kind === 'album' ? ui.detailAlbum : ui.detailArtist;
        toggleStarEntity(kind, item, () => {
          const on = Boolean(item.starred);
          detailHeart.setAttribute('aria-pressed', String(on));
          detailHeart.innerHTML = detailHeartIcon(on);
          if (on) triggerPop(detailHeart);
        });
        return;
      }
      const artistPlay = ev.target.closest('[data-artist-play]');
      if (artistPlay) {
        playArtistPage(artistPlay, artistPlay.dataset.artistPlay === '1');
        return;
      }
      const shareDetail = ev.target.closest('[data-share-detail]');
      if (shareDetail && ui.detailSongs.length) {
        openShareModal(ui.detailSongs.map(s => s.id), shareDetail.dataset.shareDetail);
        return;
      }
      const delPl = ev.target.closest('[data-delete-playlist]');
      if (delPl) {
        openDeletePlaylistModal(delPl.dataset.deletePlaylist, delPl.dataset.deletePlaylistName || '');
        return;
      }

      const playRadio = ev.target.closest('[data-play-radio-id]');
      if (playRadio) {
        const station = ui.radioStations.get(playRadio.dataset.playRadioId);
        const radio = root.OctoRadioStationsPage;
        const state = station && radio.stateOf(liveRadioNow(engine.getSnapshot()), station);
        if (station && radio.LOOKS[state].press === 'toggle') engine.togglePlay();
        else if (station) engine.playRadio(station);
        return;
      }

      const addSongBtn = ev.target.closest('[data-add-library-song]');
      if (addSongBtn) {
        ev.stopPropagation();
        requestAddSong(addSongBtn.dataset.addLibrarySong, addSongBtn.dataset.songTitle || '');
        return;
      }
      const starBtn = ev.target.closest('[data-toggle-star]');
      if (starBtn) {
        ev.stopPropagation();
        toggleStarSong(starBtn.dataset.toggleStar, starBtn.getAttribute('aria-pressed') === 'true');
        return;
      }
      const rateBtn = ev.target.closest('[data-rate-song]');
      if (rateBtn) {
        ev.stopPropagation();
        rateSong(rateBtn.dataset.rateSong, Number(rateBtn.dataset.rateVal));
        return;
      }
      const addPlBtn = ev.target.closest('[data-add-to-pl]');
      if (addPlBtn) {
        ev.stopPropagation();
        openAddToPlaylistModal(addPlBtn.dataset.addToPl);
        return;
      }
      const nextBtn = ev.target.closest('[data-play-next]');
      if (nextBtn) {
        ev.stopPropagation();
        const song = ui.detailSongs[Number(nextBtn.dataset.playNext)];
        if (song) { engine.playNext(song); toast(`Playing "${song.title}" next${onDevice()}`, 'info', queueNote({ track: song })); }
        return;
      }
      const trackMenuBtn = ev.target.closest('[data-track-menu]');
      if (trackMenuBtn) {
        ev.stopPropagation();
        if (typeof isTrackMenuOpen === 'function' && isTrackMenuOpen() && trackMenuState?.triggerEl === trackMenuBtn) {
          closeTrackMenu({ restoreFocus: true });
          return;
        }
        const rowEl = trackMenuBtn.closest('.track-row');
        const idx = Number(trackMenuBtn.dataset.trackMenu);
        const songId = rowEl?.dataset?.songId || '';
        const song = (songId && ui.stageTracks?.get(String(songId)))
          || ui.detailSongs?.[idx]
          || (songId ? { id: songId, title: rowEl?.querySelector('.track-title')?.textContent?.trim() || 'Song' } : null);
        if (song) {
          if (typeof openTrackMenu === 'function') {
            openTrackMenu({ song, trigger: trackMenuBtn });
          } else {
            const rect = typeof trackMenuBtn.getBoundingClientRect === 'function'
              ? trackMenuBtn.getBoundingClientRect()
              : { x: ev.clientX || 0, y: ev.clientY || 0 };
            openItemContextMenu({ kind: 'song', item: song, anchor: rect, triggerEl: trackMenuBtn });
          }
        }
        return;
      }

      const row = ev.target.closest('.track-row[data-song-idx]');
      if (row && ui.detailSongs.length) {
        const idx = Number(row.dataset.songIdx) || 0;
        const song = ui.detailSongs[idx];
        const clickMode = prefs?.getUser?.().defaultTrackClick || 'playQueue';
        if (clickMode === 'playNext' && song) {
          engine.playNext(song);
          toast(`Playing "${song.title}" next${onDevice()}`, 'info', queueNote({ track: song }));
        } else if (clickMode === 'enqueue' && song) {
          engine.enqueue([song]);
          toast(`Added "${song.title}" to queue${onDevice()}`, 'info', queueNote({ track: song }));
        } else if (clickMode === 'playKeep' && song) {
          const snap = engine.getSnapshot();
          if (!snap.queue.length) engine.playTracks([song], 0);
          else {
            engine.playNext(song);
            engine.next(false);
          }
        } else if (ui.detailSongs.length > SONGS_QUEUE_CAP) {
          const start = Math.max(0, Math.min(idx - 50, ui.detailSongs.length - SONGS_QUEUE_CAP));
          playTracksWithUndo(ui.detailSongs.slice(start, start + SONGS_QUEUE_CAP), idx - start);
        } else {
          playTracksWithUndo(ui.detailSongs, idx);
        }
      }
    });

    $('main-stage')?.addEventListener('change', ev => {
      const sel = ev.target.closest('[data-album-sort-select]');
      if (sel) navigateRoute({ name: 'albums', sort: sel.value });
    });

    function onStageContextMenu(ev) {
      if (ev.shiftKey) return;
      if (ev.target?.closest?.('.m-row, .m-card, [data-m-index]')) return;
      const anchor = { x: ev.clientX || 0, y: ev.clientY || 0 };
      const trackRow = ev.target?.closest?.('.track-row');
      if (trackRow) {
        ev.preventDefault();
        const songId = trackRow.dataset?.songId || '';
        const idx = Number(trackRow.dataset?.songIdx);
        const song = (songId && ui.stageTracks?.get(String(songId)))
          || (Number.isFinite(idx) ? ui.detailSongs?.[idx] : null)
          || (songId ? { id: songId, title: trackRow.querySelector('.track-title')?.textContent?.trim() || 'Song' } : null);
        if (song) openItemContextMenu({ kind: 'song', item: song, anchor, triggerEl: trackRow });
        return;
      }
      const albumCard = ev.target?.closest?.('.album-card[data-open-album], .feature-tile[data-open-album]');
      if (albumCard) {
        ev.preventDefault();
        const albumId = albumCard.dataset?.openAlbum || '';
        const album = (albumId && ui.stageAlbums?.get(String(albumId)))
          || (albumId ? {
            id: albumId,
            name: albumCard.querySelector('.album-card-title, .feature-title')?.textContent?.trim() || 'Album',
            artist: albumCard.querySelector('.album-card-sub, .feature-sub')?.textContent?.trim() || '',
          } : null);
        if (album) openItemContextMenu({ kind: 'album', item: album, anchor, triggerEl: albumCard });
        return;
      }
      const artistCard = ev.target?.closest?.('.artist-card[data-open-artist]');
      if (artistCard) {
        ev.preventDefault();
        const artistId = artistCard.dataset?.openArtist || '';
        const artist = (artistId && ui.stageArtists?.get(String(artistId)))
          || (artistId ? {
            id: artistId,
            name: artistCard.querySelector('.album-card-title')?.textContent?.trim() || 'Artist',
          } : null);
        if (artist) openItemContextMenu({ kind: 'artist', item: artist, anchor, triggerEl: artistCard });
      }
    }
    $('main-stage')?.addEventListener('contextmenu', onStageContextMenu);

    // Keyboard activation for focusable cards and rows
    $('main-stage')?.addEventListener('keydown', ev => {
      if (ev.key !== 'Enter' && ev.key !== ' ') return;
      if (ev.target.closest('button, a, input, select')) return;
      const target = ev.target.closest('.album-card, .artist-card, .feature-tile, .track-row');
      if (target) {
        ev.preventDefault();
        target.click();
      }
    });

    // Seek helper: preview smoothly during drag (`input`), commit once on `change`
    function bindSeekSlider(sliderEl, elapsedEl, flagKey) {
      if (!sliderEl) return;
      sliderEl.addEventListener('input', () => {
        ui[flagKey] = true;
        const pct = Math.max(0, Math.min(100, Number(sliderEl.value) || 0));
        sliderEl.style.setProperty('--range-pct', `${pct.toFixed(2)}%`);
        const dur = engine.getSnapshot().duration;
        if (dur > 0 && elapsedEl) {
          elapsedEl.textContent = fmtTime((pct / 100) * dur);
        }
      });
      sliderEl.addEventListener('change', () => {
        ui[flagKey] = false;
        const dur = engine.getSnapshot().duration;
        if (dur > 0) engine.seek((Number(sliderEl.value) / 100) * dur);
      });
      sliderEl.addEventListener('blur', () => { ui[flagKey] = false; });
    }

    // Dock controls
    $('dock-play')?.addEventListener('click', () => barTogglePlay());
    $('dock-prev')?.addEventListener('click', () => { triggerNudge($('dock-prev'), 'left'); engine.prev(); });
    $('dock-next')?.addEventListener('click', () => { triggerNudge($('dock-next'), 'right'); engine.next(); });
    $('dock-shuffle')?.addEventListener('click', () => engine.toggleShuffle());
    $('dock-repeat')?.addEventListener('click', () => engine.cycleRepeat());
    $('dock-mute')?.addEventListener('click', () => engine.toggleMute());
    $('dock-volume')?.addEventListener('input', ev => engine.setVolume(ev.target.value));
    bindSeekSlider($('dock-seek'), $('dock-elapsed'), 'isSeekingDock');
    $('dock-heart')?.addEventListener('click', ev => {
      ev.stopPropagation();
      const t = engine.getSnapshot().track;
      if (!t) return;
      if (isExternalLive(t)) requestAddSong(t.id, t.title || '');
      else toggleStarSong(t.id, Boolean(t.starred));
    });
    function syncDurationToggleTitles() {
      const label = ui.showRemaining ? 'Show song length' : 'Show time left';
      if ($('dock-duration')) $('dock-duration').title = label;
      if ($('imm-duration')) $('imm-duration').title = label;
    }
    function toggleShowRemaining() {
      ui.showRemaining = !ui.showRemaining;
      try { window.localStorage?.setItem('octo.player.timeLeft', ui.showRemaining ? '1' : '0'); } catch {}
      syncDurationToggleTitles();
      renderPlaybackTick(engine.getSnapshot());
    }
    $('dock-duration')?.addEventListener('click', toggleShowRemaining);
    $('imm-duration')?.addEventListener('click', toggleShowRemaining);
    syncDurationToggleTitles();

    function bindSeekTooltip(wrap, tip, seek) {
      if (!wrap || !tip || !seek) return;
      wrap.addEventListener('pointermove', ev => {
        const dur = ui.lastTickDuration;
        if (!(dur > 0) || seek.disabled) { tip.classList.remove('is-on'); return; }
        const r = seek.getBoundingClientRect();
        const frac = Math.max(0, Math.min(1, (ev.clientX - r.left) / Math.max(1, r.width)));
        tip.textContent = fmtTime(frac * dur);
        const half = tip.offsetWidth / 2;
        tip.style.left = `${Math.max(half, Math.min(r.width - half, frac * r.width))}px`;
        tip.classList.add('is-on');
      });
      wrap.addEventListener('pointerleave', () => tip.classList.remove('is-on'));
    }
    bindSeekTooltip($('dock-seek-wrap'), $('dock-seek-tip'), $('dock-seek'));
    bindSeekTooltip($('imm-seek-wrap'), $('imm-seek-tip'), $('imm-seek'));

    $('dock-quality')?.addEventListener('click', () => openSignalPathModal());
    $('dock-sleep-pill')?.addEventListener('click', () => openSettingsModal('playback'));
    $('dock-speed-pill')?.addEventListener('click', () => openSettingsModal('playback'));

    // Queue drawer
    function toggleQueueDrawer(forceState) {
      const bd = $('queue-drawer-backdrop');
      const currentlyOpen = isOverlayActive(bd);
      const open = forceState !== undefined ? Boolean(forceState) : !currentlyOpen;
      if (open && typeof closeItemContextMenu === 'function') closeItemContextMenu();
      if (open && typeof manage !== 'undefined' && manage?.closePop) manage.closePop();
      if (open) {
        if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
        if (typeof closeTrackMenu === 'function') closeTrackMenu();
        openOverlay(bd);
        doc.body.classList.add('queue-open');
        syncOverlayScrollLock();
        renderQueueList($('queue-drawer-list'), engine.getSnapshot());
        window.requestAnimationFrame?.(() => syncQueueTabThumb(true));
      } else {
        if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
        doc.body.classList.remove('queue-open');
        closeOverlay(bd, 230, syncOverlayScrollLock);
        syncOverlayScrollLock();
      }
    }
    $('dock-queue-btn')?.addEventListener('click', () => toggleQueueDrawer());
    $('queue-close-btn')?.addEventListener('click', () => toggleQueueDrawer(false));
    $('queue-clear-btn')?.addEventListener('click', clearQueueWithUndo);
    $('queue-save-btn')?.addEventListener('click', () => {
      const ids = engine.getSnapshot().queue.map(t => t.id).filter(Boolean);
      if (!ids.length) { toast('Queue is empty.'); return; }
      openCreatePlaylistModal(ids);
    });
    $('queue-autoradio-toggle')?.addEventListener('change', ev => {
      prefs?.setUser?.({ autoRadio: ev.target.checked });
      toast(`Endless Auto-Radio ${ev.target.checked ? 'enabled' : 'paused'}.`);
    });
    doc.querySelectorAll('.queue-tab').forEach(tabBtn => {
      tabBtn.addEventListener('click', () => {
        ui.queueTab = tabBtn.dataset.queueTab || 'upnext';
        if (ui.queueTab !== 'upnext' && typeof setRadioMixPopoverOpen === 'function') {
          setRadioMixPopoverOpen(false);
        }
        doc.querySelectorAll('.queue-tab').forEach(b => {
          const active = b === tabBtn;
          b.classList.toggle('active', active);
          b.setAttribute('aria-selected', String(active));
        });
        syncQueueTabThumb();
        renderQueueList($('queue-drawer-list'), engine.getSnapshot());
      });
    });
    $('queue-drawer-backdrop')?.addEventListener('click', ev => {
      if (ev.target !== $('queue-drawer-backdrop')) return;
      if ($('radio-mix-popover') && !$('radio-mix-popover').hidden) {
        setRadioMixPopoverOpen(false);
        return;
      }
      toggleQueueDrawer(false);
    });

    function bindQueueListClicks(el) {
      el?.addEventListener('click', ev => {
        const up = ev.target.closest('[data-q-up]');
        if (up) {
          ev.stopPropagation();
          const idx = Number(up.dataset.qUp);
          engine.moveTrack(idx, idx - 1);
          return;
        }
        const down = ev.target.closest('[data-q-down]');
        if (down) {
          ev.stopPropagation();
          const idx = Number(down.dataset.qDown);
          engine.moveTrack(idx, idx + 1);
          return;
        }
        const more = ev.target.closest('[data-q-menu]');
        if (more) {
          ev.stopPropagation();
          const queueIndex = Number(more.dataset.qMenu);
          const song = engine.getSnapshot().queue[queueIndex];
          if (isTrackMenuOpen() && trackMenuState?.triggerEl === more) closeTrackMenu({ restoreFocus: true });
          else if (song) openTrackMenu({ song, trigger: more, queueIndex });
          return;
        }
        const rm = ev.target.closest('[data-q-remove]');
        if (rm) { ev.stopPropagation(); engine.removeAt(Number(rm.dataset.qRemove)); return; }
        const hPlay = ev.target.closest('[data-h-play]');
        if (hPlay) {
          const track = engine.getSnapshot().history?.[Number(hPlay.dataset.hPlay)];
          if (track) engine.playTracks([track], 0);
          return;
        }
        const jump = ev.target.closest('[data-q-jump]');
        if (jump) engine.jumpTo(Number(jump.dataset.qJump));
      });
      el?.addEventListener('keydown', ev => {
        const jump = ev.target.closest('[data-q-jump]');
        if (jump && ev.altKey && (ev.key === 'ArrowUp' || ev.key === 'ArrowDown')) {
          ev.preventDefault();
          const idx = Number(jump.dataset.qJump);
          const nextIdx = ev.key === 'ArrowUp' ? idx - 1 : idx + 1;
          engine.moveTrack(idx, nextIdx);
          return;
        }
        if ((ev.key !== 'Enter' && ev.key !== ' ') || ev.target.closest('button')) return;
        const hPlay = ev.target.closest('[data-h-play]');
        if (hPlay) {
          ev.preventDefault();
          const track = engine.getSnapshot().history?.[Number(hPlay.dataset.hPlay)];
          if (track) engine.playTracks([track], 0);
          return;
        }
        if (jump) { ev.preventDefault(); engine.jumpTo(Number(jump.dataset.qJump)); }
      });
    }
    bindQueueListClicks($('queue-drawer-list'));
    bindQueueListClicks($('imm-queue-panel'));
    ui.queueDrags = new Map();
    for (const id of ['queue-drawer-list', 'imm-queue-panel']) {
      const list = $(id);
      if (!list || !root.OctoQueueDrag) continue;
      ui.queueDrags.set(list, root.OctoQueueDrag.createQueueDrag({
        list,
        onMove: (from, to) => engine.moveTrack(from, to),
        onEnd: () => renderQueueList(list, engine.getSnapshot(), id === 'imm-queue-panel'),
      }));
    }

    // Immersive Now Playing
    function setImmersiveTab(tab, { allowToggle = false } = {}) {
      const nextTab = tab === 'queue' ? 'queue' : 'lyrics';
      if (allowToggle && nextTab === ui.immTab && !ui.immPanelHidden) {
        ui.immPanelHidden = true;
      } else {
        ui.immTab = nextTab;
        ui.immPanelHidden = false;
      }
      const view = $('immersive-view');
      view?.classList.toggle('is-centered', ui.immPanelHidden);
      doc.querySelectorAll('.imm-tab').forEach(b => {
        const active = !ui.immPanelHidden && b.dataset.immTab === ui.immTab;
        b.classList.toggle('active', active);
        b.setAttribute('aria-selected', String(active));
      });
      syncImmTabThumb();
      const lyricsPanel = $('imm-lyrics-panel');
      const queuePanel = $('imm-queue-panel');
      lyricsPanel.hidden = ui.immPanelHidden || ui.immTab !== 'lyrics';
      queuePanel.hidden = ui.immPanelHidden || ui.immTab !== 'queue';
      if ((ui.immPanelHidden || ui.immTab !== 'queue') && typeof setRadioMixPopoverOpen === 'function') {
        setRadioMixPopoverOpen(false);
      }
      if (!ui.immPanelHidden && ui.immTab === 'queue') renderQueueList(queuePanel, engine.getSnapshot(), true);
      if (!ui.immPanelHidden) {
        const activePanel = ui.immTab === 'queue' ? queuePanel : lyricsPanel;
        animatePanelIn(activePanel);
      }
      if (view && !view.hidden) window.requestAnimationFrame(() => fitTitles(view));
    }
    function setImmersiveOpen(open) {
      const view = $('immersive-view');
      const wasOpen = isOverlayActive(view);
      if (open) {
        if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
        if (typeof setTrackMenuOpen === 'function') setTrackMenuOpen(false);
        if (typeof closeTrackMenu === 'function') closeTrackMenu();
        if (typeof closeItemContextMenu === 'function') closeItemContextMenu();
        if (typeof manage !== 'undefined' && manage?.closePop) manage.closePop();
        if (!wasOpen) ui.immReturnFocus = doc.activeElement;
        openOverlay(view);
        syncOverlayScrollLock();
        ui.lastQueueSig = '';
        renderPlayerChrome(engine.getSnapshot());
        if (ui.immTab === 'queue') renderQueueList($('imm-queue-panel'), engine.getSnapshot(), true);
        window.requestAnimationFrame(() => {
          fitTitles(view);
          syncImmTabThumb(true);
        });
        if (!wasOpen) $('imm-close')?.focus();
      } else {
        if (typeof setRadioMixPopoverOpen === 'function') setRadioMixPopoverOpen(false);
        if (typeof closeTrackMenu === 'function') closeTrackMenu();
        closeOverlay(view, 230, syncOverlayScrollLock);
        syncOverlayScrollLock();
        if (wasOpen && ui.immReturnFocus && typeof ui.immReturnFocus.focus === 'function') {
          try { ui.immReturnFocus.focus({ preventScroll: true }); } catch {}
          ui.immReturnFocus = null;
        }
      }
    }
    const openNowPlaying = () => {
      if (engine.getSnapshot().track || engine.getSnapshot().activeRadio) setImmersiveOpen(true);
    };
    $('dock-open-now')?.addEventListener('click', openNowPlaying);
    $('dock-art')?.addEventListener('click', openNowPlaying);
    $('dock-art')?.addEventListener('keydown', ev => {
      if (ev.key === 'Enter' || ev.key === ' ') { ev.preventDefault(); ev.stopPropagation(); openNowPlaying(); }
    });
    $('dock-lyrics-btn')?.addEventListener('click', () => {
      setImmersiveTab('lyrics');
      setImmersiveOpen(true);
    });
    $('dock-expand')?.addEventListener('click', () => setImmersiveOpen(true));
    $('imm-close')?.addEventListener('click', () => setImmersiveOpen(false));
    $('imm-play')?.addEventListener('click', () => barTogglePlay());
    $('imm-prev')?.addEventListener('click', () => { triggerNudge($('imm-prev'), 'left'); engine.prev(); });
    $('imm-next')?.addEventListener('click', () => { triggerNudge($('imm-next'), 'right'); engine.next(); });
    $('imm-shuffle')?.addEventListener('click', () => engine.toggleShuffle());
    $('imm-repeat')?.addEventListener('click', () => engine.cycleRepeat());
    $('imm-quality')?.addEventListener('click', () => openSignalPathModal());
    $('imm-codec-badge')?.addEventListener('click', () => openSignalPathModal());
    bindSeekSlider($('imm-seek'), $('imm-elapsed'), 'isSeekingImm');
    $('imm-volume')?.addEventListener('input', ev => engine.setVolume(ev.target.value));
    $('imm-vol-down')?.addEventListener('click', () => {
      const snap = engine.getSnapshot();
      const cur = snap.muted ? 0 : Number(snap.volume) || 0;
      engine.setVolume(Math.max(0, Math.round((cur - 0.1) * 100) / 100));
    });
    $('imm-vol-up')?.addEventListener('click', () => {
      const snap = engine.getSnapshot();
      const cur = snap.muted ? 0 : Number(snap.volume) || 0;
      engine.setVolume(Math.min(1, Math.round((cur + 0.1) * 100) / 100));
    });
    $('imm-vol-wrap')?.addEventListener('wheel', ev => {
      if (!ev.deltaY) return;
      ev.preventDefault();
      const snap = engine.getSnapshot();
      const cur = snap.muted ? 0 : Number(snap.volume) || 0;
      const step = ev.deltaY < 0 ? 0.05 : -0.05;
      engine.setVolume(Math.max(0, Math.min(1, Math.round((cur + step) * 100) / 100)));
    }, { passive: false });
    const openImmersiveArtist = () => {
      const artistId = $('imm-artist')?.dataset?.artistId;
      if (!artistId) return;
      setImmersiveOpen(false);
      navigateRoute({ name: 'artist', id: artistId });
    };
    $('imm-artist')?.addEventListener('click', openImmersiveArtist);
    $('imm-artist')?.addEventListener('keydown', ev => {
      if (ev.key === 'Enter' || ev.key === ' ') {
        ev.preventDefault();
        openImmersiveArtist();
      }
    });
    $('imm-heart')?.addEventListener('click', () => {
      const t = engine.getSnapshot().track;
      if (!t) return;
      if (isExternalLive(t)) requestAddSong(t.id, t.title || '');
      else toggleStarSong(t.id, Boolean(t.starred));
    });
    $('imm-rating')?.addEventListener('click', ev => {
      const btn = ev.target.closest('[data-rate-song]');
      if (btn) rateSong(btn.dataset.rateSong, Number(btn.dataset.rateVal));
    });
    $('imm-share')?.addEventListener('click', () => {
      const t = engine.getSnapshot().track;
      if (t) openShareModal([t.id], `${t.title}${t.artist ? ` - ${t.artist}` : ''}`);
    });
    $('imm-add-pl')?.addEventListener('click', () => {
      const t = engine.getSnapshot().track;
      if (t) openAddToPlaylistModal(t.id);
    });
    $('imm-more')?.addEventListener('click', ev => {
      ev.stopPropagation();
      const snap = engine.getSnapshot();
      if (snap.activeRadio || !snap.track) return;
      if (isTrackMenuOpen() && trackMenuState?.triggerEl === ev.currentTarget) {
        closeTrackMenu({ restoreFocus: true });
        return;
      }
      openTrackMenu({
        song: snap.track,
        trigger: ev.currentTarget,
        isRadio: false,
        fromImmersive: true,
      });
    });
    $('imm-lyrics-panel')?.addEventListener('click', ev => {
      if (prefs?.getUser?.().lyricsClickToSeek === false) return;
      const line = ev.target.closest('.lyric-line[data-lyric-time]');
      if (line) engine.seek(Number(line.dataset.lyricTime));
    });
    doc.querySelectorAll('.imm-tab').forEach(tabBtn => {
      tabBtn.addEventListener('click', () => setImmersiveTab(tabBtn.dataset.immTab, { allowToggle: true }));
    });

    // Modal close handlers
    $('modal-close')?.addEventListener('click', () => closeModal());
    $('modal-backdrop')?.addEventListener('click', ev => {
      if (ev.target === $('modal-backdrop') || ev.target.closest('[data-close-modal]')) closeModal();
    });

    // Global keyboard shortcuts (with modal focus trap, modifier guards, and Undo)
    doc.addEventListener('keydown', ev => {
      const tag = (ev.target?.tagName || '').toLowerCase();
      const typing = tag === 'input' || tag === 'textarea' || tag === 'select' || Boolean(ev.target?.isContentEditable);

      if (ev.key === 'Tab' && isCommandPaletteOpen()) {
        ev.preventDefault();
        $('cmd-palette-input')?.focus();
        return;
      }

      if (ev.key === 'Tab' && isOverlayActive($('modal-backdrop'))) {
        const focusables = getFocusable($('modal-backdrop'));
        if (focusables.length > 0) {
          const first = focusables[0];
          const last = focusables[focusables.length - 1];
          if (ev.shiftKey && doc.activeElement === first) {
            ev.preventDefault();
            last.focus();
          } else if (!ev.shiftKey && doc.activeElement === last) {
            ev.preventDefault();
            first.focus();
          }
        }
        return;
      }

      if (ev.key === 'Escape') {
        if (isCommandPaletteOpen()) {
          ev.preventDefault();
          closeCommandPalette({ restoreFocus: true });
          return;
        }
        if ($('radio-mix-popover') && !$('radio-mix-popover').hidden && typeof setRadioMixPopoverOpen === 'function') {
          ev.preventDefault();
          const liveTrigger = typeof getRadioMixTrigger === 'function' ? getRadioMixTrigger() : null;
          setRadioMixPopoverOpen(false);
          liveTrigger?.focus?.();
          return;
        }
        if ($('track-action-menu') && !$('track-action-menu').hidden && typeof setTrackMenuOpen === 'function') {
          ev.preventDefault();
          const prevTrackTrigger = typeof trackMenuTriggerEl !== 'undefined' ? trackMenuTriggerEl : null;
          setTrackMenuOpen(false);
          prevTrackTrigger?.focus?.();
          return;
        }
        if ($('track-menu') && isOverlayActive($('track-menu')) && typeof closeTrackMenu === 'function') {
          ev.preventDefault();
          closeTrackMenu({ restoreFocus: true });
          return;
        }
        if (typeof ui.closeSongsFilterMenu === 'function') {
          ui.closeSongsFilterMenu();
          $('songs-add-filter')?.focus();
          return;
        }
        if (isItemContextMenuOpen()) {
          ev.preventDefault();
          closeItemContextMenu({ restoreFocus: true });
          return;
        }
        if (!$('account-menu').hidden && !$('account-menu').classList.contains('is-closing')) { setAccountMenuOpen(false); (ui.accountAnchor || $('sidebar-account'))?.focus(); return; }
        if (!$('modal-backdrop').hidden && !$('modal-backdrop').classList.contains('is-closing')) closeModal();
        else if (!$('immersive-view').hidden && !$('immersive-view').classList.contains('is-closing')) setImmersiveOpen(false);
        else if (!$('queue-drawer-backdrop').hidden && !$('queue-drawer-backdrop').classList.contains('is-closing')) toggleQueueDrawer(false);
        else if (manage && manage.handleEscape(ev)) ev.preventDefault();
        return;
      }

      if (ev.key !== 'Escape' && typeof ui.closeSongsFilterMenu === 'function') return;

      if ((ev.ctrlKey || ev.metaKey) && !ev.altKey && (ev.key === 'k' || ev.key === 'K')) {
        if (isCommandPaletteOpen() || canOpenCommandPalette()) {
          ev.preventDefault();
          toggleCommandPalette();
        }
        return;
      }

      if (isCommandPaletteOpen()) {
        if (!ev.ctrlKey && !ev.metaKey && !ev.altKey) {
          if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp' || ev.key === 'Home' || ev.key === 'End') {
            ev.preventDefault();
            cmdPalette.activeIdx = stepCommandPaletteIndex(cmdPalette.activeIdx, ev.key, cmdPalette.items.length);
            syncCommandPaletteActiveDom();
          } else if (ev.key === 'Enter' && !ev.isComposing) {
            ev.preventDefault();
            const picked = cmdPalette.items[cmdPalette.activeIdx];
            if (picked) executeCommandPaletteItem(picked);
          }
        }
        return;
      }

      if (typing) return;

      if (isOverlayActive($('modal-backdrop'))) return;
      if (typeof connectUi !== 'undefined' && connectUi?.isOpen?.()) return;

      // Cmd/Ctrl+Z puts back this tab's last library change from the library tools, else
      // triggers queue Undo when available
      if ((ev.ctrlKey || ev.metaKey) && !ev.altKey && (ev.key === 'z' || ev.key === 'Z')) {
        if (manage && manage.handleUndoKey(ev)) {
          ev.preventDefault();
          return;
        }
        if (runUndo()) ev.preventDefault();
        return;
      }

      // The library list, the inspector, the sheets and the bar keep their own keys
      if (manage && manage.ownsKeys(ev.target)) return;

      if (ev.ctrlKey || ev.metaKey || ev.altKey) return;

      // WCAG 2.1.4: allow listeners to disable single-key shortcuts cleanly
      if (prefs?.getDevice?.().singleKeyShortcuts === false) return;

      if (ev.key === ' ') {
        if (ev.target?.closest?.('button, a, [role="button"]')) return;
        ev.preventDefault();
        barTogglePlay();
      } else if (ev.key === 'k' || ev.key === 'K') {
        barTogglePlay();
      } else if (ev.key === '/') {
        ev.preventDefault();
        focusGlobalSearch();
      } else if (ev.key === '?') {
        ev.preventDefault();
        openSettingsModal('shortcuts');
      } else if (ev.key === ',') {
        ev.preventDefault();
        openSettingsModal('playback');
      } else if (ev.key === 'i' || ev.key === 'I') {
        openSignalPathModal();
      } else if (ev.key === 'q' || ev.key === 'Q') {
        toggleQueueDrawer();
      } else if (ev.key === 'f' || ev.key === 'F') {
        setImmersiveOpen(!isOverlayActive($('immersive-view')));
      } else if (ev.key === 'm' || ev.key === 'M') {
        engine.toggleMute();
      } else if (ev.key === 's' || ev.key === 'S') {
        engine.toggleShuffle();
      } else if (ev.key === 'r' || ev.key === 'R') {
        engine.cycleRepeat();
      } else if (ev.key === 'n' || ev.key === 'N') {
        engine.next();
      } else if (ev.key === 'p' || ev.key === 'P') {
        engine.prev();
      } else if (ev.key === 'l' || ev.key === 'L') {
        const t = engine.getSnapshot().track;
        if (t) {
          if (isExternalLive(t)) requestAddSong(t.id, t.title || '');
          else toggleStarSong(t.id, Boolean(t.starred));
        }
      } else if (ev.key === 'ArrowRight') {
        if (ev.shiftKey) engine.next();
        else engine.seek(engine.getSnapshot().currentTime + 10);
      } else if (ev.key === 'ArrowLeft') {
        if (ev.shiftKey) engine.prev();
        else engine.seek(engine.getSnapshot().currentTime - 10);
      }
    });

    // Boot session check: consume any OIDC callback first (eliminating boot races),
    // then only drop saved credentials on explicit Subsonic auth errors (40/41/42/44).
    async function bootSession() {
      const oidcResult = await consumeOidcCallback();
      if (oidcResult.error) {
        showAuthScreen(oidcResult.error);
        return;
      }
      if (!client.isSignedIn()) {
        showAuthScreen();
        return;
      }
      const placesStore = connectStore();
      if (placesStore) {
        connectOffers.setAccount(placesStore);
        connectOffers.setConnect(connectSettings.enabled, Boolean(placesStore.readCache()));
      }
      try {
        await client.ping();
        await enterApp();
      } catch (err) {
        if (isSubsonicAuthError(err)) {
          client.signOut();
          showAuthScreen('Your previous session expired. Sign in again to continue.');
          return;
        }
        showShell();
        setError(
          err?.message || 'Could not reach your Octo server. Your sign-in is still saved.',
          () => bootSession(),
        );
      }
    }

    // Register PWA Service Worker (shell cache only, strict bypass for /rest/* and /api/*)
    if (typeof navigator !== 'undefined' && navigator.serviceWorker && typeof navigator.serviceWorker.register === 'function') {
      navigator.serviceWorker.register('/player/sw.js', { scope: '/player' }).catch(() => {});
    }

    doc.fonts?.ready?.then?.(() => syncNavThumb(true));

    bootSession();
  }

  root.OctoWebPlayer = {
    LIVE_STATE_KEY,
    OCTO_APP_URLS,
    fmtTime,
    fmtTotalDuration,
    fmtCompactDuration,
    parseCreatedTimestamp,
    sortClassicSongs,
    sortClassicArtists,
    isLosslessSong,
    extractSongFilterFacets,
    applySongFilterRules,
    describeSongFilterRules,
    greetingForHour,
    formatCodecBadge,
    initials,
    isSubsonicAuthError,
    signInWords,
    hasRadioDiscoveryExtension,
    SONG_FIX_WORDS,
    SONG_FIX_POLL_MS,
    SONG_FIX_MAX_POLL_MS,
    hasOpenSubsonicExtension,
    canOfferSongFix,
    collectCoverAliasIds,
    isActiveFixState,
    classifyFixSongState,
    diffSuggestedTags,
    canShowOpenInManage,
    computeTrackMenuPosition,
    isExternalItem,
    mapAcquisitionRow,
    phaseLabel,
    sameAlbumKey,
    aggregateAlbumEntries,
    renderAddButtonInner,
    renderDetailAddAlbumContent,
    parseRouteHash,
    artLightFromPixels,
    applyNowPlayingLight,
    clearNowPlayingLight,
    applyPageLight,
    DEFAULT_ART_FALLBACK,
    PLAYLIST_ART_FALLBACK,
    buildArtHtml,
    bindArtImageListeners,
    formatScanningLibraryMessage,
    renderScanningLibraryCard,
    buildCommandPaletteItems,
    stepCommandPaletteIndex,
    publishLiveState,
    updateDynamicFavicon,
    dashboardHref,
    boot,
  };
  root.OctoPlayer = root.OctoWebPlayer;
  root.OctoCommandPalette = {
    buildCommandPaletteItems,
    stepCommandPaletteIndex,
  };
  root.OctoSongFixWords = SONG_FIX_WORDS;

  if (typeof document !== 'undefined') {
    if (document.readyState === 'loading') {
      document.addEventListener('DOMContentLoaded', boot);
    } else {
      boot();
    }
  }
})(typeof window !== 'undefined' ? window : globalThis);
