// Move from Navidrome wizard inside the Music server pane.
// Calls POST /api/admin/migration/inspect (strictly read-only) and POST /api/admin/migration/run.
(function (root) {
  'use strict';

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function fmtNum(n) {
    return Number(n || 0).toLocaleString();
  }

  function countOf(n, one, many) {
    return `${fmtNum(n)} ${Number(n || 0) === 1 ? one : many}`;
  }

  const MIN_NEW_PASSWORD = 8;

  function joinNames(names) {
    const list = (names || []).map(String);
    if (list.length <= 1) return list.join('');
    return `${list.slice(0, -1).join(', ')} and ${list[list.length - 1]}`;
  }

  function groupPasswordOutcomes(outcomes) {
    const list = Array.isArray(outcomes) ? outcomes.filter((o) => o && o.username) : [];
    return {
      all: list,
      carried: list.filter((o) => o.status === 'carried'),
      notCarried: list.filter((o) => o.status === 'notCarried'),
      keepsOcto: list.filter((o) => o.status === 'keepsOctoPassword'),
      replaces: list.filter((o) => o.status === 'carried' && o.replacesOctoPassword),
      short: list.filter((o) => o.status === 'carried' && o.underOctoMinimum),
    };
  }

  function passwordRowsFor(outcomes) {
    const groups = groupPasswordOutcomes(outcomes);
    const rows = [];
    groups.all.forEach((o, i) => {
      if (o.status === 'notCarried') {
        rows.push({ username: o.username, kind: 'needed', reason: o.reason || '', inputId: `mig-pw-set-${i}`, keepId: '' });
      } else if (o.status === 'keepsOctoPassword') {
        rows.push({ username: o.username, kind: 'keeps', reason: o.reason || '', inputId: `mig-pw-set-${i}`, keepId: '' });
      } else if (o.status === 'carried' && o.replacesOctoPassword) {
        rows.push({ username: o.username, kind: 'replaces', reason: '', inputId: '', keepId: `mig-pw-keep-${i}` });
      }
    });
    return rows;
  }

  function passwordLead(groups) {
    const others = groups.carried.length > 0;
    if (groups.notCarried.length === 0) {
      if (groups.carried.length === groups.all.length) {
        return 'Everyone keeps their Navidrome password: they sign in to Octo with the same name and password they use now.';
      }
      if (!others) {
        return 'Octo can\'t carry these Navidrome passwords, so each person keeps the password their Octo account already has.';
      }
      return 'Everyone else keeps their Navidrome password: they sign in to Octo with the same name and password they use now.';
    }
    const names = joinNames(groups.notCarried.map((o) => o.username));
    const tail = others
      ? ' Everyone else keeps their Navidrome password and signs in to Octo with the same name and password they use now.'
      : ' Or enter Navidrome\'s password key above and check again.';
    const setOne = groups.notCarried.length === 1 ? 'Set one for them' : 'Set one for each of them';
    return `Octo can't carry the Navidrome password for ${names}. ${setOne} here before switching, so nobody is locked out.${tail}`;
  }

  function renderPasswordFieldMarkup(row, label, placeholder) {
    return `<div class="mig-field">
          <label class="mig-label" for="${esc(row.inputId)}">${esc(label)}</label>
          <div class="mig-secret-wrap">
            <input class="set-input" id="${esc(row.inputId)}" type="password" autocomplete="new-password" spellcheck="false" data-username="${esc(row.username)}" placeholder="${esc(placeholder)}" />
            <button type="button" class="mig-secret-toggle" data-target="${esc(row.inputId)}" aria-pressed="false">Show</button>
          </div>
        </div>`;
  }

  function renderPasswordRowMarkup(row) {
    const name = esc(row.username);
    if (row.kind === 'needed') {
      return `<li class="mig-pw-row is-needed">
        <div class="mig-pw-who"><span class="mig-pw-name">${name}</span><span class="mig-badge warn">Needs a password</span></div>
        <p class="mig-pw-why">${esc(row.reason)}</p>
        ${renderPasswordFieldMarkup(row, `Set a password for ${row.username}`, `At least ${MIN_NEW_PASSWORD} characters`)}
      </li>`;
    }
    if (row.kind === 'keeps') {
      return `<li class="mig-pw-row">
        <div class="mig-pw-who"><span class="mig-pw-name">${name}</span><span class="mig-badge">Keeps their Octo password</span></div>
        <p class="mig-pw-why">${esc(row.reason)}</p>
        ${renderPasswordFieldMarkup(row, `New password for ${row.username} (optional)`, 'Leave empty to keep their Octo password')}
      </li>`;
    }
    return `<li class="mig-pw-row">
        <div class="mig-pw-who"><span class="mig-pw-name">${name}</span><span class="mig-badge">Octo password changes</span></div>
        <p class="mig-pw-why">${name} already has an Octo password. The move changes it to their Navidrome password, so they sign in with the one they use in Navidrome now.</p>
        <label class="mig-pw-keep" for="${esc(row.keepId)}">
          <input type="checkbox" id="${esc(row.keepId)}" data-username="${name}" />
          <span>Keep their Octo password instead</span>
        </label>
      </li>`;
  }

  function renderPasswordOutcomesMarkup(outcomes) {
    const groups = groupPasswordOutcomes(outcomes);
    if (groups.all.length === 0) return '';
    const rows = passwordRowsFor(outcomes);
    const shortNote = groups.short.length
      ? `<p class="mig-pw-note">Kept exactly as chosen in Navidrome, even though it is shorter than the ${MIN_NEW_PASSWORD} characters Octo asks for new passwords: ${esc(joinNames(groups.short.map((o) => o.username)))}.</p>`
      : '';
    const list = rows.length ? `<ul class="mig-pw-list">${rows.map(renderPasswordRowMarkup).join('')}</ul>` : '';
    return `<div class="mig-pw-head">
        <div class="mig-pw-title">Passwords</div>
        <p class="mig-pw-lead">${esc(passwordLead(groups))}</p>
      </div>
      ${shortNote}
      ${list}`;
  }

  function findPasswordGaps(outcomes, passwords, switching) {
    const typed = passwords || {};
    const groups = groupPasswordOutcomes(outcomes);
    const missing = switching
      ? groups.notCarried.filter((o) => !typed[o.username]).map((o) => o.username)
      : [];
    const tooShort = Object.keys(typed).filter((name) => [...String(typed[name])].length < MIN_NEW_PASSWORD);
    return { missing, tooShort };
  }

  function buildPayload(fields) {
    const payload = {
      dbPath: String(fields.dbPath || '').trim(),
      switchToOctoMode: !!fields.switchToOctoMode,
    };
    const key = String(fields.passwordKey || '').trim();
    if (key) payload.passwordKey = key;
    const adminUser = String(fields.adminUsername || '').trim();
    if (adminUser) payload.adminUsername = adminUser;
    const adminPass = String(fields.adminPassword || '').trim();
    if (adminPass) payload.adminPassword = adminPass;
    const lfmKey = String(fields.lastFmApiKey || '').trim();
    if (lfmKey) payload.lastFmApiKey = lfmKey;
    const lfmSecret = String(fields.lastFmSecret || '').trim();
    if (lfmSecret) payload.lastFmSecret = lfmSecret;
    const prefixFrom = String(fields.pathPrefixFrom || '').trim();
    if (prefixFrom) {
      payload.pathPrefixFrom = prefixFrom;
      payload.pathPrefixTo = String(fields.pathPrefixTo || '').trim();
    }
    return payload;
  }

  function summarizePreviewKpis(preview) {
    const c = preview?.counts || {};
    const totalPlaylists = Number(c.playlists || 0) + Number(c.smartPlaylists || 0);
    const queuesAndShares = Number(c.playQueues || 0) + Number(c.bookmarks || 0) + Number(c.shares || 0);
    const radioAndCaps = Number(c.internetRadios || 0) + Number(c.playerCaps || 0);
    const scrobblers = Number(c.listenBrainzTokens || 0) + Number(c.lastFmSessions || 0);
    return [
      {
        label: 'Accounts',
        value: fmtNum(c.users),
        sub: `${countOf(c.libraries, 'library', 'libraries')} · ${countOf(c.userLibraryGrants, 'per-user library grant', 'per-user library grants')}`,
      },
      {
        label: 'Stars & plays',
        value: fmtNum(c.annotations),
        sub: `across ${countOf(c.songs, 'song', 'songs')} · ${countOf(c.albums, 'album', 'albums')}`,
      },
      {
        label: 'Playlists',
        value: fmtNum(totalPlaylists),
        sub: `${fmtNum(c.playlists)} manual · ${fmtNum(c.smartPlaylists)} smart`,
      },
      {
        label: 'Queues & shares',
        value: fmtNum(queuesAndShares),
        sub: `${countOf(c.playQueues, 'play queue', 'play queues')} · ${countOf(c.bookmarks, 'bookmark', 'bookmarks')} · ${countOf(c.shares, 'share', 'shares')}`,
      },
      {
        label: 'Radio & caps',
        value: fmtNum(radioAndCaps),
        sub: `${countOf(c.internetRadios, 'radio station', 'radio stations')} · ${countOf(c.playerCaps, 'player bitrate cap', 'player bitrate caps')}`,
      },
      {
        label: 'Scrobblers',
        value: fmtNum(scrobblers),
        sub: `${countOf(c.listenBrainzTokens, 'ListenBrainz token', 'ListenBrainz tokens')} · ${countOf(c.lastFmSessions, 'Last.fm session', 'Last.fm sessions')}`,
      },
    ];
  }

  function summarizeReportKpis(report) {
    const r = report || {};
    const totalAccounts = Number(r.usersCreated || 0) + Number(r.usersUpdated || 0);
    const totalPlaylists = Number(r.playlistsImported || 0) + Number(r.smartPlaylistsImported || 0);
    const totalExtras =
      Number(r.playQueuesImported || 0) +
      Number(r.bookmarksImported || 0) +
      Number(r.sharesImported || 0);
    const totalRadioCaps =
      Number(r.internetRadiosImported || 0) + Number(r.playerCapsImported || 0);
    const totalScrobblers =
      Number(r.listenBrainzTokensImported || 0) + Number(r.lastFmSessionsImported || 0);
    return [
      {
        label: 'Accounts',
        value: fmtNum(totalAccounts),
        sub: `${fmtNum(r.usersCreated)} created · ${fmtNum(r.usersUpdated)} updated`,
      },
      {
        label: 'Libraries & IDs',
        value: fmtNum(r.librariesImported),
        sub: `${countOf(r.aliasesRecorded, 'Navidrome ID kept as an alias', 'Navidrome IDs kept as aliases')}, so old links resolve`,
      },
      {
        label: 'Stars & plays',
        value: fmtNum(r.annotationsImported),
        sub:
          Number(r.songsDated || 0) > 0
            ? `Ratings, hearts, and play counts · ${countOf(r.songsDated, 'song kept the date you added it', 'songs kept the date you added them')}`
            : 'Ratings, hearts, and play counts',
      },
      {
        label: 'Playlists',
        value: fmtNum(totalPlaylists),
        sub: `${fmtNum(r.playlistsImported)} manual · ${fmtNum(r.smartPlaylistsImported)} smart`,
      },
      {
        label: 'Queues & shares',
        value: fmtNum(totalExtras),
        sub: `${countOf(r.playQueuesImported, 'play queue', 'play queues')} · ${countOf(r.bookmarksImported, 'bookmark', 'bookmarks')} · ${countOf(r.sharesImported, 'share', 'shares')}`,
      },
      {
        label: 'Scrobblers & caps',
        value: fmtNum(totalScrobblers + totalRadioCaps),
        sub: `${fmtNum(r.listenBrainzTokensImported)} ListenBrainz · ${fmtNum(r.lastFmSessionsImported)} Last.fm · ${countOf(r.internetRadiosImported, 'radio station', 'radio stations')}`,
      },
    ];
  }

  function renderKpiTiles(items) {
    return items
      .map((item) => {
        const isZero = String(item.value ?? '').trim() === '0';
        return `<div class="mig-kpi${isZero ? ' is-zero' : ''}">
          <div class="mig-kpi-label">${esc(item.label)}</div>
          <div class="mig-kpi-val">${esc(item.value)}</div>
          <div class="mig-kpi-sub">${esc(item.sub)}</div>
        </div>`;
      })
      .join('');
  }

  function defaultPeopleChoices(people, accounts, fallbackAccount) {
    const choices = {};
    const taken = new Set();
    for (const person of people || []) {
      const same = accounts.find((name) => name === person.targetUsername) || '';
      choices[person.name] = same;
      if (same) taken.add(same);
    }
    const first = (people || []).find((person) => !choices[person.name]);
    const spare = accounts.includes(fallbackAccount) ? fallbackAccount : accounts[0];
    if (first && spare && !taken.has(spare)) choices[first.name] = spare;
    return choices;
  }

  function peopleChoiceNote(people, choices, sourceName) {
    const chosen = (people || []).filter((person) => choices[person.name]);
    if (chosen.length === 0) {
      return { warn: true, text: 'Nobody is chosen yet. Pick an Octo account for at least one person.' };
    }
    const byAccount = new Map();
    for (const person of chosen) {
      const account = choices[person.name];
      byAccount.set(account, [...(byAccount.get(account) || []), person.name]);
    }
    const shared = [...byAccount]
      .filter(([, names]) => names.length > 1)
      .map(([account, names]) => `${joinNames(names)} ${names.length === 2 ? 'both' : 'all'} go to ${account}, so their music joins there.`);
    const left = people.filter((person) => !choices[person.name]);
    const rest = left.length === 1 ? left[0].name : 'The rest';
    const count = left.length === 0
      ? `${people.length === 2 ? 'Both' : `All ${fmtNum(people.length)}`} people come over.`
      : `${fmtNum(chosen.length)} of ${fmtNum(people.length)} people ${chosen.length === 1 ? 'comes' : 'come'} over. ${rest} ${left.length === 1 ? 'stays' : 'stay'} only in ${sourceName}.`;
    return { warn: false, text: [count, ...shared].join(' ') };
  }

  function needsMoreAccounts(people, choices, accounts) {
    const used = new Set(Object.values(choices));
    const staying = people.filter((person) => !choices[person.name]).length;
    return staying > accounts.filter((name) => !used.has(name)).length;
  }

  function renderPeoplePickerMarkup({ people, accounts, choices, sourceName, iconId }) {
    const rows = people
      .map((person, at) => {
        const chosen = choices[person.name] || '';
        const counts = [
          countOf(person.playlists, 'playlist', 'playlists'),
          countOf(person.favorites, 'favorite', 'favorites'),
          `${countOf(person.played, 'song', 'songs')} played`,
        ].join(', ');
        return `<li class="mig-person${chosen ? '' : ' is-off'}" data-umig-person-row="${esc(person.name)}">
            <div class="mig-person-who">
              <span class="mig-person-name" id="umig-person-${at}">${esc(person.name)}</span>
              <span class="mig-person-counts">${esc(counts)}</span>
            </div>
            <svg class="icon mig-person-arrow" aria-hidden="true"><use href="#i-caret-right"/></svg>
            <span class="mig-person-to" aria-hidden="true">Octo account</span>
            <select class="set-input mig-person-account" data-umig-person="${esc(person.name)}" aria-label="Octo account for ${esc(person.name)}" aria-describedby="umig-people-note">
              <option value="">Don't bring over</option>
              ${accounts.map((name) => `<option value="${esc(name)}"${name === chosen ? ' selected' : ''}>${esc(name)}</option>`).join('')}
            </select>
          </li>`;
      })
      .join('');
    const note = peopleChoiceNote(people, choices, sourceName);
    return `<div class="mig-group mig-people" id="umig-people">
        <div class="mig-group-title">Who gets whose music</div>
        <div class="mig-people-card">
          <div class="mig-people-sides" aria-hidden="true">
            <span><svg class="mig-people-logo"><use href="#${esc(iconId)}"/></svg>In ${esc(sourceName)}</span>
            <span>Octo account</span>
          </div>
          <ul class="mig-people-list">${rows}</ul>
        </div>
        <p class="mig-people-note${note.warn ? ' is-warn' : ''}" id="umig-people-note" role="status">${esc(note.text)}</p>
        <p class="mig-people-note" id="umig-people-more"${needsMoreAccounts(people, choices, accounts) ? '' : ' hidden'}>Someone has no Octo account yet? <button type="button" class="link-button" data-open-tab="users">Add one on the Users page</button>, then come back here.</p>
      </div>`;
  }

  function reportFollowUps(report) {
    const named = (list) => (Array.isArray(list) ? list.filter(Boolean) : []);
    const notes = [];
    const kept = named(report?.playlistsKept);
    if (kept.length > 0) {
      notes.push(
        `${countOf(kept.length, 'playlist was', 'playlists were')} changed or deleted in Octo since the last import, so ${kept.length === 1 ? 'it stays' : 'they stay'} as ${kept.length === 1 ? 'it is' : 'they are'} in Octo: ${kept.join(', ')}.`
      );
    }
    const admins = named(report?.adminsToCheck);
    if (admins.length > 0) {
      notes.push(
        `${joinNames(admins)} ${admins.length === 1 ? 'is an admin' : 'are admins'} in Navidrome but not in Octo. Change that on the Users page if you want it.`
      );
    }
    return notes.concat(named(report?.notCarried));
  }

  function renderUnmatchedMarkup(unmatched) {
    const count = Number(unmatched?.songCount || 0);
    if (count <= 0) return '';
    const one = count === 1;
    const wanted = Number(unmatched.wantedCount || 0);
    const missing = Number(unmatched.missingThereCount || 0);
    const lines = [];
    if (missing >= count) {
      lines.push(one ? 'Navidrome had lost its file too.' : 'Navidrome had lost their files too.');
    } else if (missing > 0) {
      lines.push(`Navidrome had lost the files of ${fmtNum(missing)} of them too.`);
    }
    lines.push(
      `${one ? 'It' : 'Each one'} joins your library, with its stars and playlists, when its file turns up in a library folder.`
    );
    if (wanted > 0) {
      lines.push(
        one
          ? 'Someone starred, rated or played it, or has it in a playlist.'
          : `${fmtNum(wanted)} ${wanted === 1 ? 'is' : 'are'} starred, rated, played or in a playlist.`
      );
    }
    const songs = Array.isArray(unmatched.songs) ? unmatched.songs : [];
    const rows = songs
      .map((song) => {
        const name = [song.artist, song.title].filter(Boolean).join(' - ') || song.path;
        return `<li>${esc(name)}${song.path && song.path !== name ? `<br><span class="mig-status-note">${esc(song.path)}</span>` : ''}</li>`;
      })
      .join('');
    const more = count - songs.length;
    return `<div class="mig-warn-head">
        <svg class="icon" aria-hidden="true"><use href="#i-info-fill"/></svg>
        <span>${fmtNum(count)} Navidrome ${one ? 'song has' : 'songs have'} no match in Octo</span>
        <a class="btn btn-ghost btn-sm mig-warn-head-action" href="/api/admin/migration/unmatched.csv" download>Download list</a>
      </div>
      <p class="mig-done-text">${esc(lines.join(' '))}</p>
      <details class="mig-disclosure">
        <summary>Show ${one ? 'the song' : 'the songs'}</summary>
        <div class="mig-disclosure-body"><ul class="mig-bullet-list">${rows}${more > 0 ? `<li>${fmtNum(more)} more in the list you can download.</li>` : ''}</ul></div>
      </details>`;
  }

  function placeUnmatched(doc, beside, unmatched) {
    if (!beside?.parentNode || typeof doc.createElement !== 'function') return;
    let box = beside.parentNode.querySelector?.(':scope > .mig-unmatched');
    if (!box) {
      box = doc.createElement('div');
      box.className = 'mig-warn-box is-calm mig-unmatched';
      beside.parentNode.insertBefore(box, beside);
    }
    const markup = renderUnmatchedMarkup(unmatched);
    box.hidden = markup === '';
    box.innerHTML = markup;
  }

  const WAL_WARNING_RE = /active\s+(?:wal|journal|-wal)|-wal\b/i;

  const SERVICE_SLUGS = {
    navidrome: 'navidrome',
    plex: 'plex',
    jellyfin: 'jellyfin',
    emby: 'emby',
  };

  function classifyMigrationWarnings(warnings) {
    const list = Array.isArray(warnings) ? warnings : [];
    const walWarnings = [];
    const otherWarnings = [];
    for (const item of list) {
      const text = String(item ?? '');
      if (WAL_WARNING_RE.test(text)) {
        walWarnings.push(text);
      } else if (text.trim()) {
        otherWarnings.push(text);
      }
    }
    return { walWarnings, otherWarnings };
  }

  function renderPauseServerHelpMarkup(sourceName, serviceSlug) {
    const name = esc(sourceName || 'your server');
    const slug = esc(serviceSlug || 'server');
    const dockerStop = `docker compose stop ${slug}`;
    const systemdStop = `sudo systemctl stop ${slug}`;
    return `
      <details class="mig-disclosure mig-wal-help">
        <summary>How to pause ${name} (optional)</summary>
        <div class="mig-disclosure-body mig-wal-help-body">
          <div class="mig-wal-option">
            <div class="mig-wal-option-title">Docker Compose</div>
            <div class="mig-cmd-row">
              <code class="mig-cmd">${dockerStop}</code>
              <button type="button" class="btn btn-ghost btn-sm mig-copy-btn" data-mig-copy="${dockerStop}">Copy</button>
            </div>
            <div class="mig-wal-option-hint">Start it again later with <code>docker compose start ${slug}</code>.</div>
          </div>
          <div class="mig-wal-option">
            <div class="mig-wal-option-title">Portainer, Unraid, Docker Desktop, Synology, or CasaOS</div>
            <div class="mig-wal-option-desc">Open your Containers list, find ${slug}, and click Stop.</div>
          </div>
          <div class="mig-wal-option">
            <div class="mig-wal-option-title">Linux service (systemd)</div>
            <div class="mig-cmd-row">
              <code class="mig-cmd">${systemdStop}</code>
              <button type="button" class="btn btn-ghost btn-sm mig-copy-btn" data-mig-copy="${systemdStop}">Copy</button>
            </div>
          </div>
        </div>
      </details>`;
  }

  function renderMusicFilesPreflightMarkup(musicFiles, opts) {
    if (!musicFiles || !musicFiles.status || musicFiles.status === 'not_applicable') {
      return '';
    }
    const o = opts || {};
    const status = String(musicFiles.status);
    const hasDanger = Boolean(musicFiles.doNotDeleteSourceWarning);
    const sampledCount = Number(musicFiles.sampledCount || 0);
    const foundCount = Number(musicFiles.foundCount || 0);
    const foundViaRemapCount = Number(musicFiles.foundViaRemapCount || 0);
    const octoFolder = String(musicFiles.octoMusicFolder || '').trim();
    const readOnly = Boolean(musicFiles.octoFolderReadOnly);
    const summary = String(musicFiles.summary || '').trim();
    const recheckBtnId = String(o.recheckBtnId || '').trim();
    const applyRemapBtnId = String(o.applyRemapBtnId || '').trim();

    let modClass = 'is-warn';
    let iconId = 'i-warning';
    let title = 'Music folder check';
    let counterBadgeClass = 'warn';
    if (status === 'verified') {
      modClass = 'is-verified';
      iconId = 'i-check-circle';
      title = 'Music files verified in place';
      counterBadgeClass = 'ok';
    } else if (status === 'remap_suggested') {
      modClass = 'is-remap';
      iconId = 'i-folder';
      title = 'Music files found under a different folder path';
      counterBadgeClass = 'info';
    } else if (status === 'partial') {
      modClass = 'is-warn';
      iconId = 'i-warning';
      title = 'Some music libraries are not visible to Octo yet';
      counterBadgeClass = 'warn';
    } else if (status === 'not_visible') {
      modClass = hasDanger ? 'is-alert is-danger' : 'is-alert';
      iconId = 'i-warning';
      title = 'Octo cannot see your music files yet';
      counterBadgeClass = hasDanger ? 'bad' : 'warn';
    } else if (status === 'folder_missing') {
      modClass = hasDanger ? 'is-alert is-danger' : 'is-alert';
      iconId = 'i-warning';
      title = "Octo's music folder is not mounted";
      counterBadgeClass = hasDanger ? 'bad' : 'warn';
    }

    const metaPills = [];
    if (sampledCount > 0) {
      let counterText = `${fmtNum(foundCount)} / ${fmtNum(sampledCount)} found`;
      if (status === 'verified') {
        counterText = `${fmtNum(foundCount)} / ${fmtNum(sampledCount)} verified`;
      } else if (status === 'remap_suggested' && foundViaRemapCount > 0) {
        counterText = `${fmtNum(foundViaRemapCount)} / ${fmtNum(sampledCount)} matched via remap`;
      }
      metaPills.push(`<span class="mig-badge ${counterBadgeClass} mig-files-counter">${esc(counterText)}</span>`);
    }
    if (octoFolder) {
      metaPills.push(`<span class="mig-badge mig-files-folder-pill"><code>${esc(octoFolder)}</code></span>`);
    }
    if (readOnly) {
      metaPills.push('<span class="mig-badge mig-files-ro-badge">Read-only mount</span>');
    }

    const recheckBtnHtml = `<button type="button" class="btn btn-ghost btn-sm mig-files-recheck"${recheckBtnId ? ` id="${esc(recheckBtnId)}"` : ''}>Re-check folder</button>`;

    const safetyHtml = hasDanger
      ? `<div class="mig-files-safety-note" role="alert">
          <svg class="icon" aria-hidden="true"><use href="#i-warning"/></svg>
          <span><strong>Do not delete your old server or container yet.</strong> Migration imports your database (playlists, favorites, history, and accounts), not your audio files.</span>
        </div>`
      : '';

    const suggestedFrom = String(musicFiles.suggestedPrefixFrom || '').trim();
    const suggestedTo = String(musicFiles.suggestedPrefixTo || '').trim();
    const suggestedToDisplay = suggestedTo || octoFolder;
    const showRemapStrip = Boolean(suggestedFrom) && (status === 'remap_suggested' || Boolean(applyRemapBtnId));
    const remapHtml = showRemapStrip
      ? `<div class="mig-files-remap-bar">
          <span class="mig-files-remap-paths">
            <code>${esc(suggestedFrom)}</code> -> <code>${esc(suggestedToDisplay)}</code>
          </span>
          ${applyRemapBtnId ? `<button type="button" class="btn btn-primary btn-sm" id="${esc(applyRemapBtnId)}" data-prefix-from="${esc(suggestedFrom)}" data-prefix-to="${esc(suggestedTo)}">Apply path mapping &amp; re-check</button>` : ''}
        </div>`
      : '';

    const libs = Array.isArray(musicFiles.libraries) ? musicFiles.libraries : [];
    const showLibs = libs.length > 1 || libs.some((lib) => lib && (lib.status === 'not_visible' || lib.status === 'partial'));
    const libsHtml = showLibs
      ? `<div class="mig-files-libs">
          ${libs.map((lib) => {
            const libStatus = String(lib?.status || 'not_visible');
            const libFound = Number(lib?.found || 0);
            const libSampled = Number(lib?.sampled || 0);
            let badgeCls = 'bad';
            let badgeText = `${fmtNum(libFound)} / ${fmtNum(libSampled)} not visible`;
            if (libStatus === 'verified') {
              badgeCls = 'ok';
              badgeText = `${fmtNum(libFound)} / ${fmtNum(libSampled)} verified`;
            } else if (libStatus === 'partial') {
              badgeCls = 'warn';
              badgeText = `${fmtNum(libFound)} / ${fmtNum(libSampled)} partial`;
            } else if (libStatus === 'remap_suggested') {
              badgeCls = 'info';
              badgeText = `${fmtNum(libFound)} / ${fmtNum(libSampled)} via remap`;
            } else if (libStatus === 'folder_missing') {
              badgeCls = 'bad';
              badgeText = libSampled > 0 ? `${fmtNum(libFound)} / ${fmtNum(libSampled)} folder missing` : 'folder missing';
            } else if (libStatus === 'not_applicable' && libSampled === 0) {
              badgeCls = '';
              badgeText = 'no tracks sampled';
            }
            const libPath = String(lib?.sourcePath || '').trim();
            return `<div class="mig-files-lib-row" data-lib-status="${esc(libStatus)}">
              <div class="mig-files-lib-info">
                <span class="mig-files-lib-name">${esc(lib?.name || 'Music library')}</span>
                ${libPath ? `<code class="mig-files-lib-path">${esc(libPath)}</code>` : ''}
              </div>
              <span class="mig-badge${badgeCls ? ` ${badgeCls}` : ''} mig-files-lib-badge">${esc(badgeText)}</span>
            </div>`;
          }).join('')}
        </div>`
      : '';

    const guidance = Array.isArray(musicFiles.guidance)
      ? musicFiles.guidance.map((g) => String(g ?? '').trim()).filter(Boolean)
      : [];
    const openGuide = status === 'not_visible' || status === 'folder_missing';
    const guideSummary = status === 'verified' ? 'Storage notes' : 'How to make your music files visible to Octo';
    const guideHtml = guidance.length > 0
      ? `<details class="mig-files-guide"${openGuide ? ' open' : ''}>
          <summary>${esc(guideSummary)}</summary>
          <ul class="mig-bullet-list mig-files-guide-list">
            ${guidance.map((line) => `<li>${esc(line)}</li>`).join('')}
          </ul>
        </details>`
      : '';

    return `<div class="mig-files-card ${modClass}" data-music-files-status="${esc(status)}">
      <div class="mig-files-head">
        <div class="mig-files-head-main">
          <div class="mig-files-title-row">
            <svg class="icon mig-files-icon" aria-hidden="true"><use href="#${iconId}"/></svg>
            <span class="mig-files-title">${esc(title)}</span>
          </div>
          ${metaPills.length ? `<div class="mig-files-meta">${metaPills.join('')}</div>` : ''}
        </div>
        ${recheckBtnHtml}
      </div>
      ${summary ? `<p class="mig-files-summary">${esc(summary)}</p>` : ''}
      ${safetyHtml}
      ${remapHtml}
      ${libsHtml}
      ${guideHtml}
    </div>`;
  }

  function shouldAnimateSteps() {
    if (typeof root.matchMedia !== 'function') return false;
    try {
      return !root.matchMedia('(prefers-reduced-motion: reduce)').matches;
    } catch (_) {
      return false;
    }
  }

  function readScanProgress(statusData) {
    const lib = statusData?.library || null;
    const mb = statusData?.musicBackend || null;
    const scanning = Boolean(lib?.scanning || mb?.scanning);
    const num = (v) => (typeof v === 'number' && Number.isFinite(v) && v >= 0 ? v : null);
    const songs = num(lib?.songs ?? mb?.tracks);
    const scanPhaseRaw = lib?.scanPhase ?? mb?.scanPhase;
    const scanPhase = typeof scanPhaseRaw === 'string' && scanPhaseRaw.trim() ? scanPhaseRaw.trim().toLowerCase() : null;
    const scanListed = num(lib?.scanListed ?? mb?.scanListed);
    const scanRead = num(lib?.scanRead ?? mb?.scanRead);
    const scanTotal = num(lib?.scanTotal ?? mb?.scanTotal);
    return { scanning, songs, scanPhase, scanListed, scanRead, scanTotal };
  }

  function summarizeImportProgressDetail(report, isUniversal) {
    const r = report || {};
    if (!isUniversal) {
      const accounts = Number(r.usersCreated || 0) + Number(r.usersUpdated || 0);
      const annotations = Number(r.annotationsImported || 0);
      const playlists = Number(r.playlistsImported || 0) + Number(r.smartPlaylistsImported || 0);
      return `${fmtNum(accounts)} ${accounts === 1 ? 'account' : 'accounts'}, ${fmtNum(annotations)} stars & plays, ${fmtNum(playlists)} ${playlists === 1 ? 'playlist' : 'playlists'}`;
    }
    const parts = [];
    const playable = Number(r.ownedMatched || 0) + Number(r.streamingHybridTracks || 0);
    if (playable > 0) parts.push(`${fmtNum(playable)} ${playable === 1 ? 'track' : 'tracks'}`);
    const playlists = Number(r.playlistsImported || 0) + Number(r.playlistsMerged || 0) + Number(r.smartPlaylistsImported || 0);
    if (playlists > 0) parts.push(`${fmtNum(playlists)} ${playlists === 1 ? 'playlist' : 'playlists'}`);
    const favs = Number(r.annotationsImported || 0) + Number(r.pendingFavoritesSaved || 0);
    if (favs > 0) parts.push(`${fmtNum(favs)} stars & favorites`);
    const plays = Number(r.playEventsImported || 0);
    if (plays > 0) parts.push(`${fmtNum(plays)} listens`);
    return parts.length ? parts.join(', ') : 'Migration data saved';
  }

  function buildMigrationMilestones(includeModeSwitch) {
    const stages = [
      {
        id: 'snapshot',
        label: 'Taking pre-migration safety backup snapshot',
        detail: 'Saving rollback snapshot before writing...',
        state: 'active',
      },
      {
        id: 'import',
        label: 'Importing accounts, playlists, favorites & listening history',
        detail: 'Waiting...',
        state: 'pending',
      },
    ];
    if (includeModeSwitch) {
      stages.push({
        id: 'mode',
        label: 'Saving Octo built-in server mode',
        detail: 'Waiting...',
        state: 'pending',
      });
    }
    return stages;
  }

  function stageIconSymbol(stageState) {
    if (stageState === 'done') return 'i-check';
    if (stageState === 'active') return 'i-circle-notch';
    if (stageState === 'warn') return 'i-warning';
    return 'i-circle-dashed';
  }

  function renderStageListHtml(stages) {
    return `<ol class="mig-stage-list">${stages.map((st) => {
      const cls = `mig-stage-item is-${esc(st.state || 'pending')}`;
      const spinCls = st.state === 'active' ? ' is-spin' : '';
      return `<li class="${cls}" data-stage-id="${esc(st.id || '')}" data-stage-state="${esc(st.state || 'pending')}">
        <span class="mig-stage-icon" aria-hidden="true">
          <svg class="icon${spinCls}" aria-hidden="true"><use href="#${stageIconSymbol(st.state)}"/></svg>
        </span>
        <div class="mig-stage-copy">
          <div class="mig-stage-label">${esc(st.label)}</div>
          ${st.detail ? `<div class="mig-stage-detail">${esc(st.detail)}</div>` : ''}
        </div>
      </li>`;
    }).join('')}</ol>`;
  }

  function renderLiveProgressMarkup(title, stages, pct, indeterminate) {
    const fillStyle = indeterminate ? '' : ` style="width:${Math.max(0, Math.min(100, Number(pct || 0)))}%"`;
    const isDone = !indeterminate && Number(pct || 0) >= 100;
    return `
      <div class="mig-handoff-head">
        <span class="mig-handoff-title">${esc(title)}</span>
        <span class="mig-handoff-pct">${indeterminate ? 'Working...' : `${Math.round(Number(pct || 0))}%`}</span>
      </div>
      <div class="mig-progress-track${indeterminate ? ' is-indeterminate' : ''}" role="progressbar" aria-valuemin="0" aria-valuemax="100"${indeterminate ? '' : ` aria-valuenow="${Math.round(Number(pct || 0))}"`}>
        <div class="mig-progress-fill${isDone ? ' is-done' : ''}"${fillStyle}></div>
      </div>
      ${renderStageListHtml(stages)}`;
  }

  function renderHandoffMarkup(view) {
    const toneCls = view.complete ? ' is-complete' : view.warn ? ' is-warn' : '';
    const indeterminate = view.pct === null || view.pct === undefined;
    const fillStyle = indeterminate ? '' : ` style="width:${Math.max(0, Math.min(100, Number(view.pct)))}%"`;
    const badgeText = view.badge || (indeterminate ? 'In progress' : `${Math.round(Number(view.pct))}%`);
    let footHtml = '';
    if (view.earlyPlayerHref && view.earlySongs > 0) {
      footHtml = `<div class="mig-handoff-foot">
        <span class="mig-hint">You can start browsing while the rest of your folder finishes scanning.</span>
        <a class="btn btn-ghost btn-sm" href="${esc(view.earlyPlayerHref)}" target="_blank" rel="noopener">Open Web Player (${fmtNum(view.earlySongs)} ready)</a>
      </div>`;
    } else if (view.showRetry) {
      footHtml = `<div class="mig-handoff-foot">
        <span class="mig-hint">${esc(view.retryNote || 'Octo did not answer yet. You can check again once the server finishes restarting.')}</span>
        <button type="button" class="btn btn-ghost btn-sm" id="${esc(view.retryBtnId)}">Retry check</button>
      </div>`;
    }
    return `
      <div class="mig-handoff-card${toneCls}" data-handoff-phase="${esc(view.phase || 'restarting')}">
        <div class="mig-handoff-head">
          <span class="mig-handoff-title">${esc(view.title)}</span>
          <span class="mig-handoff-pct">${esc(badgeText)}</span>
        </div>
        <div class="mig-progress-track${indeterminate ? ' is-indeterminate' : ''}" role="progressbar" aria-valuemin="0" aria-valuemax="100"${indeterminate ? '' : ` aria-valuenow="${Math.round(Number(view.pct))}"`}>
          <div class="mig-progress-fill${view.complete ? ' is-done' : ''}"${fillStyle}></div>
        </div>
        ${renderStageListHtml(view.stages)}
        ${footHtml}
      </div>`;
  }

  const SWITCH_STEPS = ['Import', 'Restart', 'Index your music', 'Play'];
  const SWITCH_ROW_DESC = 'Octo then serves your library, accounts and playlists itself over OpenSubsonic, with no other music server needed. After Import: one restart (5 to 10 seconds) applies it, then Octo indexes every song with live progress on its own page. Saves Server.Mode = "Octo" to settings.json.';
  const SWITCH_HEADLINE = 'Imported. One step left';
  const SWITCH_BADGE = 'Restart to switch to Octo';

  function switchSummaryTail() {
    return 'Restart Octo now to switch over to its own library. It is back in 5 to 10 seconds, then indexes your music with progress on its own page.';
  }

  function renderSwitchNextStepHtml(btnId, moreHtml) {
    const track = SWITCH_STEPS.map((label, i) => {
      const cls = i === 0 ? 'is-done' : i === 1 ? 'is-next' : '';
      const mark = i === 0
        ? '<svg class="icon" aria-hidden="true"><use href="#i-check"/></svg>'
        : String(i + 1);
      return `<li class="${cls}"${i === 1 ? ' aria-current="step"' : ''}><span class="mig-next-num">${mark}</span><span>${esc(label)}</span></li>`;
    }).join('');
    return `<div class="mig-next-step">
      <ol class="mig-next-track" aria-label="Moving to Octo">${track}</ol>
      <div class="mig-next-row">
        <button type="button" class="btn btn-primary mig-next-cta" id="${esc(btnId)}">
          <svg class="icon" aria-hidden="true"><use href="#i-arrows-clockwise"/></svg>
          <span>Restart Octo now</span>
        </button>
        <span class="mig-next-note">Switches to Octo's own library. Indexing follows on its own page.</span>
      </div>
      ${moreHtml ? `<div class="mig-next-more">${moreHtml}</div>` : ''}
    </div>`;
  }

  async function readErrorMessage(response, fallback) {
    try {
      const data = await response.json();
      if (data && typeof data.error === 'string' && data.error.trim()) {
        return data.error.trim();
      }
      if (data && typeof data.message === 'string' && data.message.trim()) {
        return data.message.trim();
      }
    } catch (_) {
    }
    return fallback;
  }

  function mount(opts) {
    const doc = opts.document;
    const api = opts.api;
    const toast = opts.toast || (() => {});
    const onModeSwitched = opts.onModeSwitched || (() => {});
    const onExitFocus = opts.onExitFocus || (() => {});
    const onFocusChange = opts.onFocusChange || (() => {});
    const onRestartAndTrack = typeof opts.onRestartAndTrack === 'function' ? opts.onRestartAndTrack : null;
    const onSwitchRequested = typeof opts.onSwitchRequested === 'function' ? opts.onSwitchRequested : null;
    const getPlayerUrl = typeof opts.getPlayerUrl === 'function' ? opts.getPlayerUrl : null;
    const nowFn = typeof opts.now === 'function' ? opts.now : () => Date.now();
    const restartPollMs = typeof opts.restartPollMs === 'number' ? opts.restartPollMs : 1500;
    const restartGraceMs = typeof opts.restartGraceMs === 'number' ? opts.restartGraceMs : 1500;
    const scanPollMs = typeof opts.scanPollMs === 'number' ? opts.scanPollMs : 2000;
    const restartTimeoutMs = typeof opts.restartTimeoutMs === 'number' ? opts.restartTimeoutMs : 60_000;

    const rootEl = doc.getElementById('navidrome-migration-section');
    if (!rootEl) return null;

    const navCardEl = doc.getElementById('mig-navidrome-card');
    const focusBarEl = doc.getElementById('mig-focus-bar');
    const focusCrumbEl = doc.getElementById('mig-focus-crumb');
    const exitFocusBtn = doc.getElementById('mig-exit-focus-btn');
    const focusAllSourcesBtn = doc.getElementById('mig-focus-all-sources-btn');
    let hub = null;

    const stepPills = [
      doc.getElementById('mig-pill-1'),
      doc.getElementById('mig-pill-2'),
      doc.getElementById('mig-pill-3'),
    ];
    const panelInspect = doc.getElementById('mig-step-inspect');
    const panelReview = doc.getElementById('mig-step-review');
    const panelDone = doc.getElementById('mig-step-done');

    const errorEl = doc.getElementById('mig-error');
    const dbPathInput = doc.getElementById('mig-db-path');
    const passwordKeyInput = doc.getElementById('mig-password-key');
    const adminUserInput = doc.getElementById('mig-admin-user');
    const adminPassInput = doc.getElementById('mig-admin-pass');
    const inspectForm = panelInspect;
    const inspectBtn = doc.getElementById('mig-inspect-btn');
    const inspectStatus = doc.getElementById('mig-inspect-status');

    const reviewPathEl = doc.getElementById('mig-review-path');
    const reviewBadgesEl = doc.getElementById('mig-review-badges');
    const reviewKpisEl = doc.getElementById('mig-review-kpis');
    const reviewFilesEl = doc.getElementById('mig-review-files');
    const reviewWarnBox = doc.getElementById('mig-review-warn');
    const reviewWarnTitle = doc.getElementById('mig-review-warn-title');
    const reviewWarnIcon = doc.getElementById('mig-review-warn-icon');
    const reviewWarnList = doc.getElementById('mig-review-warn-list');
    const reviewWalHelp = doc.getElementById('mig-review-wal-help');
    const reviewKeyWrap = doc.getElementById('mig-review-key-wrap');
    const reviewKeyInput = doc.getElementById('mig-review-password-key');
    const reviewKeyRecheckBtn = doc.getElementById('mig-recheck-key-btn');
    const reviewLfmWrap = doc.getElementById('mig-review-lastfm-wrap');
    const reviewLfmKeyInput = doc.getElementById('mig-lastfm-key');
    const reviewLfmSecretInput = doc.getElementById('mig-lastfm-secret');
    const rollbackListEl = doc.getElementById('mig-rollback-list');
    const switchModeInput = doc.getElementById('mig-switch-mode');
    const changeFileBtn = doc.getElementById('mig-change-file-btn');
    const backBtn = doc.getElementById('mig-back-btn');
    const runBtn = doc.getElementById('mig-run-btn');
    const runStatus = doc.getElementById('mig-run-status');
    const runProgressEl = doc.getElementById('mig-run-progress');

    const doneBannerEl = doc.getElementById('mig-done-banner');
    const doneHeadlineEl = doc.getElementById('mig-done-headline');
    const doneBadgesEl = doc.getElementById('mig-done-badges');
    const doneSummaryEl = doc.getElementById('mig-done-summary');
    const doneCtaRowEl = doc.getElementById('mig-done-cta-row');
    const doneHandoffEl = doc.getElementById('mig-done-handoff');
    const doneKpisEl = doc.getElementById('mig-done-kpis');
    const doneNotesBox = doc.getElementById('mig-done-notes');
    const doneNotesList = doc.getElementById('mig-done-notes-list');
    const doneResetBtn = doc.getElementById('mig-done-reset-btn');

    let activeHandoff = null;
    let activeProgress = null;
    let activeUnmatched = null;

    function resolvePlayerUrl(statusData) {
      const fromStatus = typeof statusData?.playerUrl === 'string' && statusData.playerUrl.trim()
        ? statusData.playerUrl.trim()
        : '';
      if (fromStatus) return fromStatus;
      const fromGetter = getPlayerUrl ? String(getPlayerUrl() || '').trim() : '';
      return fromGetter || '/player/';
    }

    function makeCancelableSession() {
      return { cancelled: false, timers: new Set() };
    }

    function cancelSession(session) {
      if (!session) return;
      session.cancelled = true;
      for (const entry of session.timers) {
        clearTimeout(entry.id);
        entry.resolve(false);
      }
      session.timers.clear();
    }

    function waitForSession(session, ms) {
      if (!session || session.cancelled) return Promise.resolve(false);
      return new Promise((resolve) => {
        const entry = {
          id: null,
          resolve,
        };
        entry.id = setTimeout(() => {
          session.timers.delete(entry);
          resolve(!session.cancelled);
        }, Math.max(0, ms));
        session.timers.add(entry);
      });
    }

    function cancelHandoff() {
      cancelSession(activeHandoff);
      activeHandoff = null;
      cancelSession(activeUnmatched);
      activeUnmatched = null;
    }

    function cancelProgress() {
      cancelSession(activeProgress);
      activeProgress = null;
    }

    function beginLiveMigrationProgress(containerEl, includeModeSwitch) {
      cancelProgress();
      const session = makeCancelableSession();
      activeProgress = session;
      const stages = buildMigrationMilestones(includeModeSwitch);
      if (containerEl) {
        containerEl.hidden = false;
        containerEl.innerHTML = renderLiveProgressMarkup('Importing into Octo', stages, 0, true);
      }
      return {
        session,
        stages,
        async finish(report, isUniversal) {
          if (!containerEl || session.cancelled) return;
          const animate = shouldAnimateSteps();
          const total = stages.length;
          const details = {
            snapshot: report?.preSnapshotTaken ? 'Safety snapshot saved' : 'Snapshot skipped',
            import: summarizeImportProgressDetail(report, isUniversal),
            mode: report?.switchedToOctoMode ? 'Octo mode saved (ready to restart)' : 'Server mode unchanged',
          };
          for (let i = 0; i < total; i += 1) {
            if (session.cancelled) return;
            stages[i].state = 'done';
            stages[i].detail = details[stages[i].id] || 'Complete';
            if (i + 1 < total) {
              stages[i + 1].state = 'active';
              stages[i + 1].detail = 'Finishing...';
            }
            const pct = Math.round(((i + 1) / total) * 100);
            containerEl.innerHTML = renderLiveProgressMarkup(
              i + 1 === total ? 'Migration saved' : 'Importing into Octo',
              stages,
              pct,
              false,
            );
            if (animate) {
              const ok = await waitForSession(session, 180);
              if (!ok) return;
            }
          }
          if (activeProgress === session) {
            activeProgress = null;
          }
        },
        hide() {
          if (containerEl) {
            containerEl.hidden = true;
            containerEl.innerHTML = '';
          }
          if (activeProgress === session) {
            cancelProgress();
          }
        },
      };
    }

    let state = {
      step: 1,
      busy: false,
      preview: null,
      report: null,
      hadWalWarning: false,
      lastMusicFilesStatus: null,
      lastDbPath: '',
      pathPrefixFrom: '',
      pathPrefixTo: '',
      passwordRows: [],
    };

    function passwordsSlot() {
      const existing = doc.getElementById('mig-review-passwords');
      if (existing || !panelReview || typeof doc.createElement !== 'function') return existing;
      const slot = doc.createElement('div');
      slot.id = 'mig-review-passwords';
      slot.className = 'mig-passwords';
      slot.hidden = true;
      const anchor = panelReview.querySelector?.('.mig-switch-row');
      if (anchor?.parentNode) anchor.parentNode.insertBefore(slot, anchor);
      else panelReview.appendChild?.(slot);
      return slot;
    }

    function readPasswordDrafts() {
      const drafts = {};
      for (const row of state.passwordRows) {
        const input = row.inputId ? doc.getElementById(row.inputId) : null;
        const keep = row.keepId ? doc.getElementById(row.keepId) : null;
        drafts[row.username] = { value: input ? String(input.value || '') : '', keep: Boolean(keep?.checked) };
      }
      return drafts;
    }

    function renderPasswords(outcomes) {
      const slot = passwordsSlot();
      const drafts = readPasswordDrafts();
      state.passwordRows = passwordRowsFor(outcomes);
      if (!slot) return;
      const html = renderPasswordOutcomesMarkup(outcomes);
      slot.innerHTML = html;
      slot.hidden = !html;
      for (const row of state.passwordRows) {
        const draft = drafts[row.username];
        if (!draft) continue;
        const input = row.inputId ? doc.getElementById(row.inputId) : null;
        if (input && draft.value) input.value = draft.value;
        const keep = row.keepId ? doc.getElementById(row.keepId) : null;
        if (keep && draft.keep) keep.checked = true;
      }
    }

    function collectPasswordChoices() {
      const passwords = {};
      const keepOctoPasswords = [];
      for (const [username, draft] of Object.entries(readPasswordDrafts())) {
        if (draft.value) passwords[username] = draft.value;
        if (draft.keep) keepOctoPasswords.push(username);
      }
      return { passwords, keepOctoPasswords };
    }

    function isMigrationPaneActive() {
      const pane = rootEl.closest?.('section[data-pane="migration"]')
        || doc.querySelector?.('section[data-pane="migration"]');
      if (!pane) return true;
      return Boolean(pane.classList?.contains?.('active'));
    }

    function syncFocusMode() {
      const paneActive = isMigrationPaneActive();
      if (!paneActive) {
        cancelHandoff();
        cancelProgress();
      }
      const hubState = hub?.getHubState?.() || { step: 1, selectedSource: null };
      const navVisible = Boolean(navCardEl && !navCardEl.hidden);
      const hubActive = hubState.step > 1;
      const focused = paneActive && (navVisible || hubActive);
      doc.body?.classList?.toggle?.('mig-focused', focused);
      if (focusBarEl) focusBarEl.hidden = !focused;
      if (focusCrumbEl) {
        if (navVisible) {
          focusCrumbEl.textContent = 'Move from Navidrome';
        } else if (hubActive && hubState.selectedSource?.name) {
          focusCrumbEl.textContent = `Move from ${hubState.selectedSource.name}`;
        } else {
          focusCrumbEl.textContent = 'Move to Octo';
        }
      }
      onFocusChange(focused);
      return focused;
    }

    function fallbackCopy(text, onDone, onFail) {
      let copied = false;
      let ta = null;
      try {
        if (typeof doc.createElement === 'function' && doc.body?.appendChild && typeof doc.execCommand === 'function') {
          ta = doc.createElement('textarea');
          ta.value = text;
          ta.setAttribute?.('readonly', '');
          if (ta.style) {
            ta.style.position = 'fixed';
            ta.style.opacity = '0';
            ta.style.pointerEvents = 'none';
          }
          doc.body.appendChild(ta);
          ta.select?.();
          copied = doc.execCommand('copy') === true;
        }
      } catch (_) {
        copied = false;
      } finally {
        ta?.remove?.();
      }
      if (copied) {
        onDone();
        return;
      }
      if (typeof onFail === 'function') onFail();
      toast('Copy failed. Select and copy the command manually.');
    }

    function copyCommandText(text, btn) {
      const setLabel = (label) => {
        if (!btn) return;
        const prev = btn.dataset?.migCopyLabel || btn.textContent || 'Copy';
        if (btn.dataset) btn.dataset.migCopyLabel = prev;
        btn.textContent = label;
        clearTimeout(btn._migCopyTimer);
        btn._migCopyTimer = setTimeout(() => {
          btn.textContent = prev;
        }, 1600);
      };
      const done = () => setLabel('Copied');
      const fail = () => setLabel('Copy failed');
      const nav = root.navigator || (typeof navigator !== 'undefined' ? navigator : null);
      if (nav?.clipboard && typeof nav.clipboard.writeText === 'function') {
        Promise.resolve(nav.clipboard.writeText(text)).then(done).catch(() => {
          fallbackCopy(text, done, fail);
        });
        return;
      }
      fallbackCopy(text, done, fail);
    }

    function setError(message) {
      if (!errorEl) return;
      if (message) {
        errorEl.textContent = message;
        errorEl.hidden = false;
      } else {
        errorEl.textContent = '';
        errorEl.hidden = true;
      }
    }

    function setStep(step) {
      state.step = step;
      if (panelInspect) panelInspect.hidden = step !== 1;
      if (panelReview) panelReview.hidden = step !== 2;
      if (panelDone) panelDone.hidden = step !== 3;
      stepPills.forEach((pill, idx) => {
        if (!pill) return;
        const n = idx + 1;
        pill.classList.toggle('is-active', n === step);
        pill.classList.toggle('is-done', n < step);
      });
    }

    function setBusy(busy, message) {
      state.busy = busy;
      if (inspectBtn) inspectBtn.disabled = busy;
      if (runBtn) runBtn.disabled = busy;
      if (reviewKeyRecheckBtn) reviewKeyRecheckBtn.disabled = busy;
      const walReinspectBtn = doc.getElementById('mig-wal-reinspect-btn');
      if (walReinspectBtn) walReinspectBtn.disabled = busy;
      const filesRecheckBtn = doc.getElementById('mig-files-recheck-btn');
      if (filesRecheckBtn) filesRecheckBtn.disabled = busy;
      const filesRemapBtn = doc.getElementById('mig-files-apply-remap-btn');
      if (filesRemapBtn) filesRemapBtn.disabled = busy;
      if (inspectStatus) inspectStatus.textContent = busy && state.step === 1 ? message || '' : '';
      if (runStatus) runStatus.textContent = busy && state.step === 2 ? message || '' : '';
    }

    function collectFields() {
      const keyVal =
        (state.step === 2 && reviewKeyInput && reviewKeyInput.value.trim()) ||
        (passwordKeyInput ? passwordKeyInput.value : '');
      return {
        dbPath: dbPathInput ? dbPathInput.value : '',
        passwordKey: keyVal,
        adminUsername: adminUserInput ? adminUserInput.value : '',
        adminPassword: adminPassInput ? adminPassInput.value : '',
        lastFmApiKey: reviewLfmKeyInput ? reviewLfmKeyInput.value : '',
        lastFmSecret: reviewLfmSecretInput ? reviewLfmSecretInput.value : '',
        pathPrefixFrom: state.pathPrefixFrom,
        pathPrefixTo: state.pathPrefixTo,
        switchToOctoMode: switchModeInput ? !!switchModeInput.checked : true,
      };
    }

    function renderPreview(preview) {
      state.preview = preview;
      const { walWarnings, otherWarnings } = classifyMigrationWarnings(preview.warnings);
      const hasWal = walWarnings.length > 0;
      const walResolved = state.hadWalWarning && !hasWal;
      state.hadWalWarning = hasWal;

      const mfStatus = preview.musicFiles?.status || null;
      const filesJustVerified =
        Boolean(state.lastMusicFilesStatus) &&
        state.lastMusicFilesStatus !== 'verified' &&
        state.lastMusicFilesStatus !== 'not_applicable' &&
        mfStatus === 'verified';
      state.lastMusicFilesStatus = mfStatus;

      if (reviewPathEl) reviewPathEl.textContent = preview.dbPath || '';
      if (reviewBadgesEl) {
        const badges = [
          `<span class="mig-badge ok">navidrome.db schema ${esc(preview.schemaVersion)}</span>`,
        ];
        if (preview.customPasswordKeyRequired) {
          badges.push('<span class="mig-badge warn">Password key needed</span>');
        } else if (preview.passwordKeyVerified) {
          badges.push('<span class="mig-badge ok">Passwords verified</span>');
        }
        if (mfStatus === 'verified') {
          badges.push('<span class="mig-badge ok">Sample files found</span>');
        } else if (preview.musicFiles?.doNotDeleteSourceWarning) {
          badges.push('<span class="mig-badge warn">Music folder check</span>');
        }
        if (walResolved) {
          badges.push('<span class="mig-badge ok">Flushed and ready</span>');
        }
        reviewBadgesEl.innerHTML = badges.join('');
      }
      if (walResolved) {
        toast('Navidrome is paused and flushed. Ready for a clean import.', 'ok');
      }
      if (filesJustVerified) {
        toast('Music files verified in place. Ready to import.', 'ok');
      }
      if (reviewKpisEl) {
        reviewKpisEl.innerHTML = renderKpiTiles(summarizePreviewKpis(preview));
      }
      if (reviewFilesEl) {
        const filesHtml = renderMusicFilesPreflightMarkup(preview.musicFiles, {
          sourceName: 'Navidrome',
          isServer: true,
          recheckBtnId: 'mig-files-recheck-btn',
          applyRemapBtnId: 'mig-files-apply-remap-btn',
        });
        reviewFilesEl.innerHTML = filesHtml;
        reviewFilesEl.hidden = !filesHtml;
      }

      const needKey = !!preview.customPasswordKeyRequired;
      const needLfm = !!preview.needsLastFmKeys;
      const isCalmOnly = hasWal && !needKey && !needLfm && otherWarnings.length === 0;
      const showWarnBox = needKey || needLfm || hasWal || otherWarnings.length > 0;
      if (reviewWarnBox) {
        reviewWarnBox.hidden = !showWarnBox;
        reviewWarnBox.classList?.toggle?.('is-calm', isCalmOnly);
      }
      const warnIconEl = reviewWarnIcon || reviewWarnBox?.querySelector?.('.mig-warn-head use');
      if (isCalmOnly) {
        if (reviewWarnTitle) reviewWarnTitle.textContent = 'Navidrome is still running (safe to continue)';
        if (warnIconEl) warnIconEl.setAttribute?.('href', '#i-info-fill');
        if (reviewWarnList) {
          reviewWarnList.innerHTML = '';
          reviewWarnList.hidden = true;
        }
      } else {
        if (reviewWarnTitle) reviewWarnTitle.textContent = 'Action recommended before importing';
        if (warnIconEl) warnIconEl.setAttribute?.('href', '#i-warning');
        if (reviewWarnList) {
          reviewWarnList.innerHTML = otherWarnings.map((w) => `<li>${esc(w)}</li>`).join('');
          reviewWarnList.hidden = otherWarnings.length === 0;
        }
      }
      const reviewWalReinspectBtn = doc.getElementById('mig-wal-reinspect-btn');
      if (reviewWalReinspectBtn) reviewWalReinspectBtn.hidden = !hasWal;
      if (reviewWalHelp) {
        if (hasWal) {
          reviewWalHelp.hidden = false;
          reviewWalHelp.innerHTML = `
            <p class="mig-wal-note">Your live database is safe. Octo already read a private copy including its active <code>-wal</code> journal and never modifies Navidrome's folder. Pausing Navidrome first is optional and only flushes plays or stars from the last minute. If nobody is listening right now, you can import safely as-is.</p>
            ${renderPauseServerHelpMarkup('Navidrome', 'navidrome')}`;
        } else {
          reviewWalHelp.hidden = true;
          reviewWalHelp.innerHTML = '';
        }
      }
      if (reviewKeyWrap) {
        reviewKeyWrap.hidden = !needKey;
        if (needKey && reviewKeyInput && passwordKeyInput && !reviewKeyInput.value && passwordKeyInput.value) {
          reviewKeyInput.value = passwordKeyInput.value;
        }
      }
      if (reviewLfmWrap) reviewLfmWrap.hidden = !needLfm;
      renderPasswords(preview.passwordOutcomes);

      const rollback = Array.isArray(preview.rollbackNotes) ? preview.rollbackNotes : [];
      if (rollbackListEl) {
        rollbackListEl.innerHTML = rollback.map((line) => `<li>${esc(line)}</li>`).join('');
      }
    }

    function renderNavDoneCta(switchedToOcto, playerHref) {
      if (!doneCtaRowEl) return;
      doneCtaRowEl.hidden = false;
      if (switchedToOcto) {
        doneCtaRowEl.innerHTML = renderSwitchNextStepHtml(
          'mig-restart-now-btn',
          '<button type="button" class="btn btn-ghost btn-sm" data-open-tab="users">Open Users</button>'
        );
      } else {
        doneCtaRowEl.innerHTML = `<div class="mig-actions-group">
          <a class="btn btn-primary" href="${esc(playerHref || resolvePlayerUrl())}" target="_blank" rel="noopener">Open Web Player</a>
          <button type="button" class="btn btn-ghost" data-open-tab="users">Open Users</button>
        </div>`;
      }
    }

    function renderReport(report) {
      cancelHandoff();
      state.report = report;
      if (doneHeadlineEl) {
        doneHeadlineEl.textContent = report.switchedToOctoMode ? SWITCH_HEADLINE : 'Migration complete';
      }
      doneBannerEl?.classList?.toggle?.('is-next', Boolean(report.switchedToOctoMode));
      doneBannerEl?.querySelector?.('.mig-done-medallion use')
        ?.setAttribute?.('href', report.switchedToOctoMode ? '#i-arrows-clockwise' : '#i-check-circle');
      if (doneBadgesEl) {
        const badges = [];
        if (report.preSnapshotTaken) {
          badges.push('<span class="mig-badge ok">Safety snapshot saved</span>');
        }
        if (report.switchedToOctoMode) {
          badges.push(`<span class="mig-badge is-next">${SWITCH_BADGE}</span>`);
        } else {
          badges.push('<span class="mig-badge">Server mode unchanged</span>');
        }
        doneBadgesEl.innerHTML = badges.join('');
      }
      if (doneSummaryEl) {
        if (report.switchedToOctoMode) {
          const importedLine = summarizeImportProgressDetail(report, false);
          const snapLine = report.preSnapshotTaken ? ' A safety snapshot was saved first.' : '';
          doneSummaryEl.textContent = `Imported ${importedLine} into Octo.${snapLine} ${switchSummaryTail()}`;
        } else {
          doneSummaryEl.textContent = 'Your Navidrome accounts, stars, playlists, queues, and shares have been imported into Octo. Switch Library backend to Octo (built-in) above whenever you are ready.';
        }
      }
      renderNavDoneCta(Boolean(report.switchedToOctoMode), resolvePlayerUrl());
      if (doneHandoffEl) {
        doneHandoffEl.hidden = true;
        doneHandoffEl.innerHTML = '';
      }
      if (doneKpisEl) {
        doneKpisEl.innerHTML = renderKpiTiles(summarizeReportKpis(report));
      }

      const notes = [];
      if (Array.isArray(report.usersNeedingPasswordReset) && report.usersNeedingPasswordReset.length > 0) {
        notes.push(
          `Octo has no password ${joinNames(report.usersNeedingPasswordReset)} would know yet, because their Navidrome password couldn't be carried. Set one for each on the Users page before switching to Octo.`
        );
      }
      const setHere = (Array.isArray(report.passwordOutcomes) ? report.passwordOutcomes : [])
        .filter((o) => o?.status === 'setHere')
        .map((o) => o.username);
      if (setHere.length > 0) {
        notes.push(`Tell ${joinNames(setHere)} the new password you set, since it differs from the one they used in Navidrome.`);
      }
      if (Array.isArray(report.lastFmUsersToRelink) && report.lastFmUsersToRelink.length > 0) {
        notes.push(
          `A Last.fm link works only with the Last.fm keys Navidrome used, so ${joinNames(report.lastFmUsersToRelink)} can link again on the Last.fm page.`
        );
      }
      if (Array.isArray(report.smartPlaylistsAsManual) && report.smartPlaylistsAsManual.length > 0) {
        notes.push(
          `These smart playlists use rules Octo can't read, so they came in as regular playlists of the songs Navidrome had in them: ${report.smartPlaylistsAsManual.join(', ')}.`
        );
      }
      if (Array.isArray(report.smartPlaylistsCapped) && report.smartPlaylistsCapped.length > 0) {
        notes.push(`A smart playlist plays up to 2,000 songs. ${report.smartPlaylistsCapped.join(' ')}`);
      }
      notes.push(...reportFollowUps(report));
      if (doneNotesBox && doneNotesList) {
        doneNotesBox.hidden = notes.length === 0;
        doneNotesList.innerHTML = notes.map((n) => `<li>${esc(n)}</li>`).join('');
      }
    }

    async function showUnmatched(beside) {
      if (!beside?.parentNode) return;
      cancelSession(activeUnmatched);
      const session = makeCancelableSession();
      activeUnmatched = session;
      try {
        do {
          const res = await api('/api/admin/migration/progress');
          const unmatched = res?.ok ? (await res.json())?.unmatched : null;
          if (session.cancelled) return;
          placeUnmatched(doc, beside, unmatched);
          if (!unmatched?.looking) return;
        } while (await waitForSession(session, scanPollMs));
      } catch (_) {
        toast('Could not check which Navidrome songs have no match. Open Move to Octo again to see them.');
      }
    }

    async function notifyRestartHook(event) {
      if (onRestartAndTrack) {
        try {
          await onRestartAndTrack(event);
        } catch (_) {
        }
        return;
      }
      if (event?.phase === 'active') {
        root.OctoServerMode?.applyStatusMode?.(doc, 'octo');
        root.OctoServerMode?.applyManagePanes?.(doc, 'octo');
      }
    }

    function applyHandoffRender(flow, view, options = {}) {
      const ready = Boolean(options.ready);
      const activeMode = Boolean(options.activeMode);
      const playerHref = options.playerHref || resolvePlayerUrl(options.status);
      const readySummary = options.readySummary || '';
      if (flow === 'universal') {
        hub?.applyHandoffState?.(view, { ready, activeMode, playerHref, readySummary });
        return;
      }
      if (doneHandoffEl) {
        doneHandoffEl.hidden = false;
        doneHandoffEl.innerHTML = renderHandoffMarkup(view);
      }
      if (activeMode && doneBadgesEl && state.report) {
        const badges = [];
        if (state.report.preSnapshotTaken) {
          badges.push('<span class="mig-badge ok">Safety snapshot saved</span>');
        }
        badges.push('<span class="mig-badge ok">Octo mode active</span>');
        doneBadgesEl.innerHTML = badges.join('');
      }
      if (ready) {
        doneBannerEl?.classList?.remove?.('is-next');
        doneBannerEl?.querySelector?.('.mig-done-medallion use')?.setAttribute?.('href', '#i-check-circle');
        if (doneHeadlineEl) doneHeadlineEl.textContent = 'Octo is live';
        if (doneSummaryEl && readySummary) doneSummaryEl.textContent = readySummary;
        renderNavDoneCta(false, playerHref);
        showUnmatched(doneNotesBox);
      } else if (doneCtaRowEl) {
        doneCtaRowEl.hidden = true;
      }
    }

    async function startRestartHandoff(flow, handoffOpts = {}) {
      cancelHandoff();
      const session = makeCancelableSession();
      activeHandoff = session;
      const skipRestartPost = Boolean(handoffOpts.skipRestartPost);
      const retryBtnId = flow === 'universal' ? 'umig-handoff-retry-btn' : 'mig-handoff-retry-btn';
      const stages = [
        {
          id: 'restart',
          label: 'Restarting Octo server',
          detail: skipRestartPost ? 'Checking if Octo is back online...' : 'Sending restart request...',
          state: 'active',
        },
        { id: 'active', label: 'Octo built-in server active', detail: 'Waiting for server restart...', state: 'pending' },
        { id: 'scan', label: 'Scanning your music library', detail: 'Starts automatically once Octo is back', state: 'pending' },
      ];

      applyHandoffRender(flow, {
        phase: 'restarting',
        title: 'Switching to Octo built-in server',
        badge: 'Step 1 of 3',
        pct: null,
        stages,
      });

      let sawDisconnect = skipRestartPost;
      const startedAt = nowFn();
      const deadline = startedAt + restartTimeoutMs;

      if (!skipRestartPost) {
        try {
          await api('/api/admin/restart', { method: 'POST' });
        } catch (_) {
          sawDisconnect = true;
        }
        if (session.cancelled) return null;

        stages[0].detail = 'Waiting for Octo to come back online (usually 5 to 10 seconds)...';
        applyHandoffRender(flow, {
          phase: 'restarting',
          title: 'Switching to Octo built-in server',
          badge: 'Restarting...',
          pct: null,
          stages,
        });
      }

      let initialStatus = null;
      while (!session.cancelled && nowFn() < deadline) {
        const ok = await waitForSession(session, restartPollMs);
        if (!ok || session.cancelled) return null;
        const elapsed = nowFn() - startedAt;
        try {
          const res = await api('/api/admin/status', { cache: 'no-store' });
          if (!res || !res.ok) {
            sawDisconnect = true;
            continue;
          }
          const data = await res.json();
          const runningMode = typeof data?.startupMode === 'string' ? data.startupMode.trim().toLowerCase() : '';
          const isOctoRunning = runningMode === 'octo';
          const returnedAfterDrop = !runningMode && sawDisconnect && elapsed >= restartGraceMs;
          if (isOctoRunning || returnedAfterDrop) {
            initialStatus = data;
            break;
          }
        } catch (_) {
          sawDisconnect = true;
        }
      }

      if (session.cancelled) return null;

      if (!initialStatus) {
        stages[0].state = 'warn';
        stages[0].detail = 'Octo did not answer within 60 seconds.';
        applyHandoffRender(flow, {
          phase: 'timeout',
          title: 'Still waiting for Octo to restart',
          badge: 'Timed out',
          pct: 0,
          warn: true,
          showRetry: true,
          retryBtnId,
          retryNote: 'Check your container or service status, then retry checking.',
          stages,
        });
        toast('Octo did not answer within 60 seconds.', 'error');
        if (activeHandoff === session) activeHandoff = null;
        return null;
      }

      stages[0].state = 'done';
      stages[0].detail = 'Octo server restarted';
      stages[1].state = 'active';
      stages[1].detail = 'Refreshing admin UI into Octo mode...';
      applyHandoffRender(flow, {
        phase: 'active',
        title: 'Activating Octo built-in server',
        badge: 'Step 2 of 3',
        pct: 38,
        stages,
      }, { activeMode: true, status: initialStatus });

      await notifyRestartHook({ phase: 'active', status: initialStatus });
      if (session.cancelled) return null;

      stages[1].state = 'done';
      stages[1].detail = 'Running built-in OpenSubsonic server';

      let latestStatus = initialStatus;
      let sawScanning = false;
      let zeroGracePolls = 0;

      while (!session.cancelled) {
        const prog = readScanProgress(latestStatus);
        const playerHref = resolvePlayerUrl(latestStatus);

        if (prog.scanning) {
          sawScanning = true;
          let scanDetail = 'Finding music files...';
          let pct = null;
          let badge = 'Scanning...';
          if (prog.scanTotal !== null && prog.scanTotal > 0) {
            const readCount = prog.scanRead ?? 0;
            const rawPct = Math.round((readCount / prog.scanTotal) * 100);
            pct = Math.max(4, Math.min(99, rawPct));
            badge = `${pct}%`;
            scanDetail = `Indexing ${fmtNum(readCount)} of ${fmtNum(prog.scanTotal)} songs...`;
          } else if (prog.scanListed !== null && prog.scanListed > 0) {
            scanDetail = `Finding music files (${fmtNum(prog.scanListed)} found)...`;
          } else if (prog.songs !== null && prog.songs > 0) {
            scanDetail = `Scanning library (${fmtNum(prog.songs)} ${prog.songs === 1 ? 'song' : 'songs'} indexed)...`;
          }
          stages[2].state = 'active';
          stages[2].detail = scanDetail;
          applyHandoffRender(flow, {
            phase: 'scanning',
            title: 'Scanning your music library',
            badge,
            pct,
            earlyPlayerHref: prog.songs && prog.songs > 0 ? playerHref : '',
            earlySongs: prog.songs || 0,
            stages,
          }, { activeMode: true, status: latestStatus, playerHref });
          await notifyRestartHook({ phase: 'scanning', status: latestStatus, progress: prog });
        } else if (!sawScanning && (prog.songs === null || prog.songs === 0) && zeroGracePolls < 1) {
          zeroGracePolls += 1;
          stages[2].state = 'active';
          stages[2].detail = 'Checking initial library scan...';
          applyHandoffRender(flow, {
            phase: 'scanning',
            title: 'Checking your music library',
            badge: 'Step 3 of 3',
            pct: null,
            stages,
          }, { activeMode: true, status: latestStatus, playerHref });
        } else {
          const songCount = prog.songs ?? 0;
          const readyDetail = songCount > 0
            ? `${fmtNum(songCount)} ${songCount === 1 ? 'song' : 'songs'} ready in Octo!`
            : 'Library ready. Add music on the Library folder page anytime.';
          stages[2].state = 'done';
          stages[2].detail = readyDetail;
          const readySummary = songCount > 0
            ? `${readyDetail} Your migrated accounts, playlists, and listening history are ready in the Web Player.`
            : 'Octo built-in server is live. Point your Library folder at your music and open the Web Player whenever you are ready.';
          applyHandoffRender(flow, {
            phase: 'ready',
            title: 'Octo is live and ready',
            badge: 'Ready',
            pct: 100,
            complete: true,
            stages,
          }, { ready: true, activeMode: true, status: latestStatus, playerHref, readySummary });
          await notifyRestartHook({ phase: 'ready', status: latestStatus, progress: prog });
          toast('Octo built-in server is live and ready.', 'ok');
          if (activeHandoff === session) activeHandoff = null;
          return latestStatus;
        }

        const ok = await waitForSession(session, scanPollMs);
        if (!ok || session.cancelled) return null;
        try {
          const res = await api('/api/admin/status', { cache: 'no-store' });
          if (res?.ok) {
            latestStatus = await res.json();
          }
        } catch (_) {
        }
      }
      return null;
    }

    async function runInspect() {
      const nextDbPath = String(dbPathInput ? dbPathInput.value : '').trim();
      if (state.lastDbPath && nextDbPath && nextDbPath !== state.lastDbPath) {
        state.pathPrefixFrom = '';
        state.pathPrefixTo = '';
        state.lastMusicFilesStatus = null;
      }
      const payload = buildPayload(collectFields());
      if (!payload.dbPath) {
        setError('Enter the path to your navidrome.db file first.');
        dbPathInput?.focus();
        return null;
      }
      state.lastDbPath = payload.dbPath;
      setError('');
      setBusy(true, 'Inspecting navidrome.db read-only...');
      try {
        const res = await api('/api/admin/migration/inspect', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(payload),
        });
        if (!res.ok) {
          const msg = await readErrorMessage(res, `Inspection failed (${res.status}).`);
          setError(msg);
          return null;
        }
        const preview = await res.json();
        renderPreview(preview);
        setStep(2);
        return preview;
      } catch (err) {
        setError(err?.message || 'Could not reach Octo to inspect the database.');
        return null;
      } finally {
        setBusy(false, '');
      }
    }

    async function runImport() {
      const payload = buildPayload(collectFields());
      if (!payload.dbPath) {
        setError('Database path is missing.');
        return null;
      }
      const unusable = Array.isArray(state.preview?.unusableUsernames) ? state.preview.unusableUsernames : [];
      if (unusable.length) {
        setError(
          `Octo can't make an account for ${joinNames(unusable.map((u) => `"${u.username}"`))}. Rename them on Navidrome's Users page, then check again. The reasons are listed above.`
        );
        return null;
      }
      const choices = collectPasswordChoices();
      const gaps = findPasswordGaps(state.preview?.passwordOutcomes, choices.passwords, payload.switchToOctoMode);
      if (gaps.tooShort.length) {
        setError(`A new password needs at least ${MIN_NEW_PASSWORD} characters. Check the one for ${joinNames(gaps.tooShort)}.`);
        return null;
      }
      if (gaps.missing.length) {
        setError(
          `Set a password for ${joinNames(gaps.missing)} before switching. Octo can't carry their Navidrome password, and switching without one would lock them out. To import now and set passwords later, turn off the switch below.`
        );
        return null;
      }
      if (Object.keys(choices.passwords).length) payload.passwords = choices.passwords;
      if (choices.keepOctoPasswords.length) payload.keepOctoPasswords = choices.keepOctoPasswords;
      cancelHandoff();
      setError('');
      setBusy(true, 'Taking safety snapshot and importing...');
      const progress = beginLiveMigrationProgress(runProgressEl, Boolean(payload.switchToOctoMode));
      try {
        const res = await api('/api/admin/migration/run', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(payload),
        });
        if (!res.ok) {
          progress.hide();
          const msg = await readErrorMessage(res, `Migration failed (${res.status}).`);
          setError(msg);
          return null;
        }
        const report = await res.json();
        await progress.finish(report, false);
        progress.hide();
        renderReport(report);
        setStep(3);
        if (report.switchedToOctoMode) {
          onModeSwitched('Octo');
        }
        toast('Navidrome data imported into Octo.', { source: 'navidrome', iconSymbol: 'b-navidrome' });
        return report;
      } catch (err) {
        progress.hide();
        setError(err?.message || 'Could not reach Octo to run the migration.');
        return null;
      } finally {
        setBusy(false, '');
      }
    }

    function wireSecretToggles() {
      rootEl.querySelectorAll('.mig-secret-toggle[data-target]').forEach((btn) => {
        btn.addEventListener('click', () => {
          const target = doc.getElementById(btn.getAttribute('data-target'));
          if (!target) return;
          const showing = target.type === 'text';
          target.type = showing ? 'password' : 'text';
          btn.textContent = showing ? 'Show' : 'Hide';
          btn.setAttribute('aria-pressed', String(!showing));
        });
      });
    }

    wireSecretToggles();

    inspectForm?.addEventListener('submit', (e) => {
      e.preventDefault();
      runInspect();
    });

    reviewKeyRecheckBtn?.addEventListener('click', () => {
      if (passwordKeyInput && reviewKeyInput) {
        passwordKeyInput.value = reviewKeyInput.value;
      }
      runInspect();
    });

    function resetNavPreflightState() {
      state.hadWalWarning = false;
      state.lastMusicFilesStatus = null;
      state.lastDbPath = '';
      state.pathPrefixFrom = '';
      state.pathPrefixTo = '';
    }

    dbPathInput?.addEventListener('input', () => {
      const nextDbPath = String(dbPathInput.value || '').trim();
      if (nextDbPath !== state.lastDbPath) {
        state.pathPrefixFrom = '';
        state.pathPrefixTo = '';
        state.lastMusicFilesStatus = null;
      }
    });

    changeFileBtn?.addEventListener('click', () => {
      cancelHandoff();
      cancelProgress();
      setError('');
      resetNavPreflightState();
      setStep(1);
    });

    backBtn?.addEventListener('click', () => {
      cancelHandoff();
      cancelProgress();
      setError('');
      resetNavPreflightState();
      setStep(1);
    });

    runBtn?.addEventListener('click', () => {
      runImport();
    });

    doneResetBtn?.addEventListener('click', () => {
      cancelHandoff();
      cancelProgress();
      setError('');
      state.preview = null;
      state.report = null;
      resetNavPreflightState();
      setStep(1);
    });

    doc.getElementById('mig-back-to-hub-btn')?.addEventListener('click', () => {
      resetNavPreflightState();
    });

    rootEl.addEventListener('click', (ev) => {
      const pwToggle = ev.target?.closest?.('.mig-pw-list .mig-secret-toggle[data-target]');
      if (pwToggle) {
        const target = doc.getElementById(pwToggle.getAttribute('data-target'));
        if (!target) return;
        const showing = target.type === 'text';
        target.type = showing ? 'password' : 'text';
        pwToggle.textContent = showing ? 'Show' : 'Hide';
        pwToggle.setAttribute('aria-pressed', String(!showing));
        return;
      }
      const copyBtn = ev.target?.closest?.('[data-mig-copy]');
      if (copyBtn) {
        const cmd = copyBtn.getAttribute('data-mig-copy');
        if (cmd) copyCommandText(cmd, copyBtn);
        return;
      }
      if (ev.target?.closest?.('#mig-wal-reinspect-btn')) {
        runInspect();
        return;
      }
      if (ev.target?.closest?.('#mig-files-recheck-btn')) {
        runInspect();
        return;
      }
      const applyRemapBtn = ev.target?.closest?.('#mig-files-apply-remap-btn');
      if (applyRemapBtn) {
        if (state.busy) return;
        state.pathPrefixFrom = applyRemapBtn.getAttribute?.('data-prefix-from') ?? applyRemapBtn.dataset?.prefixFrom ?? '';
        state.pathPrefixTo = applyRemapBtn.getAttribute?.('data-prefix-to') ?? applyRemapBtn.dataset?.prefixTo ?? '';
        applyRemapBtn.disabled = true;
        runInspect().finally(() => {
          applyRemapBtn.disabled = false;
        });
        return;
      }
      if (ev.target?.closest?.('#mig-restart-now-btn')) {
        if (onSwitchRequested) onSwitchRequested({ flow: 'navidrome' });
        else startRestartHandoff('navidrome');
        return;
      }
      if (ev.target?.closest?.('#mig-handoff-retry-btn')) {
        startRestartHandoff('navidrome', { skipRestartPost: true });
      }
    });

    function returnToAllSources() {
      cancelHandoff();
      cancelProgress();
      setError('');
      resetNavPreflightState();
      if (navCardEl) navCardEl.hidden = true;
      if (hub) {
        hub.returnToSourcePicker();
      } else {
        syncFocusMode();
      }
    }

    focusAllSourcesBtn?.addEventListener('click', () => {
      returnToAllSources();
    });

    exitFocusBtn?.addEventListener('click', () => {
      cancelHandoff();
      cancelProgress();
      doc.body?.classList?.remove?.('mig-focused');
      if (focusBarEl) focusBarEl.hidden = true;
      onFocusChange(false);
      onExitFocus();
    });

    setStep(1);

    hub = mountUniversalHub({
      doc,
      api,
      toast,
      onModeSwitched,
      onStateChange: syncFocusMode,
      navCardEl,
      dbPathInput,
      beginLiveMigrationProgress,
      startRestartHandoff,
      onSwitchRequested,
      cancelHandoff,
      cancelProgress,
      resolvePlayerUrl,
    });

    syncFocusMode();

    function markSwitched() {
      cancelHandoff();
      const liveSummary = 'Octo now serves your library itself. Your accounts, playlists and listening history are in the Web Player.';
      if (state.report?.switchedToOctoMode) {
        applyHandoffRender('navidrome', { phase: 'ready', title: '', stages: [] }, { ready: true, activeMode: true, readySummary: liveSummary });
        if (doneHandoffEl) {
          doneHandoffEl.hidden = true;
          doneHandoffEl.innerHTML = '';
        }
      }
      hub?.markSwitched?.(liveSummary);
    }

    return {
      getState: () => ({ ...state }),
      runInspect,
      runImport,
      renderPreview,
      renderReport,
      setStep,
      syncFocusMode,
      startRestartHandoff,
      cancelHandoff,
      markSwitched,
      hub,
    };
  }

  // ── Universal "Move to Octo" 13-Source Migration Hub ───────────────────────

  const DEFAULT_SOURCES = [
    { kind: 'navidrome', id: 'navidrome', name: 'Navidrome', group: 'servers', iconId: 'b-navidrome', brandAccent: '#3B9EFF', pills: ['Users', 'Playlists', 'Ratings & plays'], inputModes: ['db'], isServer: true, supportsHybridStreaming: false },
    { kind: 'plex', id: 'plex', name: 'Plex / Plexamp', group: 'servers', iconId: 'b-mig-plex', brandAccent: '#F5B72F', pills: ['Each person', 'Playlists', 'Ratings & plays'], inputModes: ['api', 'db'], isServer: true, supportsHybridStreaming: false },
    { kind: 'jellyfin', id: 'jellyfin', name: 'Jellyfin', group: 'servers', iconId: 'b-mig-jellyfin', brandAccent: '#38BDF8', pills: ['Each person', 'Playlists', 'Favorites & plays'], inputModes: ['api', 'db'], isServer: true, supportsHybridStreaming: false },
    { kind: 'emby', id: 'emby', name: 'Emby', group: 'servers', iconId: 'b-mig-emby', brandAccent: '#6AD063', pills: ['Each person', 'Playlists', 'Favorites & plays'], inputModes: ['api', 'db'], isServer: true, supportsHybridStreaming: false },
    { kind: 'open-subsonic', id: 'open-subsonic', name: 'OpenSubsonic', group: 'servers', iconId: 'b-mig-opensubsonic', brandAccent: '#FFD147', pills: ['Playlists', 'Favorites', 'Radios'], inputModes: ['api'], isServer: true, supportsHybridStreaming: false },
    { kind: 'youtube-music', id: 'youtube-music', name: 'YouTube Music', group: 'streaming', iconId: 'b-svc-youtube-music', brandAccent: '#FF4444', pills: ['Playlist URL', 'Takeout', 'Zero-Wait Stream'], inputModes: ['url', 'file'], isServer: false, supportsHybridStreaming: true },
    { kind: 'apple-music', id: 'apple-music', name: 'Apple Music / iTunes', group: 'streaming', iconId: 'b-svc-apple-music', brandAccent: '#FF4D63', pills: ['Library.xml', 'Ratings & plays', 'TuneMyMusic'], inputModes: ['file'], isServer: false, supportsHybridStreaming: true },
    { kind: 'spotify', id: 'spotify', name: 'Spotify', group: 'streaming', iconId: 'b-svc-spotify', brandAccent: '#2EE66E', pills: ['Privacy ZIP', 'CSV / URL', 'Zero-Wait Stream'], inputModes: ['url', 'file'], isServer: false, supportsHybridStreaming: true },
    { kind: 'tidal', id: 'tidal', name: 'TIDAL', group: 'streaming', iconId: 'b-svc-tidal', brandAccent: '#E2E8F0', pills: ['TuneMyMusic CSV', 'ISRC match', 'Zero-Wait Stream'], inputModes: ['file'], isServer: false, supportsHybridStreaming: true },
    { kind: 'qobuz', id: 'qobuz', name: 'Qobuz', group: 'streaming', iconId: 'b-svc-qobuz', brandAccent: '#E2E8F0', pills: ['TuneMyMusic CSV', 'ISRC match', 'Zero-Wait Stream'], inputModes: ['file'], isServer: false, supportsHybridStreaming: true },
    { kind: 'last-fm', id: 'last-fm', name: 'Last.fm', group: 'history', iconId: 'b-lastfm', brandAccent: '#F03A31', pills: ['Play history', 'Loved tracks', 'Offline CSV / JSON'], inputModes: ['file'], isServer: false, supportsHybridStreaming: false },
    { kind: 'listen-brainz', id: 'listen-brainz', name: 'ListenBrainz', group: 'history', iconId: 'b-listenbrainz', brandAccent: '#F58F5B', pills: ['Play history', 'Loved tracks', 'Keyless API'], inputModes: ['api', 'file'], isServer: false, supportsHybridStreaming: false },
    { kind: 'playlist-files', id: 'playlist-files', name: 'Playlist Files', group: 'history', iconId: 'b-mig-playlist-files', brandAccent: '#5DE4DB', pills: ['M3U / M3U8', 'PLS / XSPF', 'CSV / TXT'], inputModes: ['file'], isServer: false, supportsHybridStreaming: true },
  ];

  const SOURCE_GUIDES = {
    plex: [
      'API mode: Enter your Plex URL (e.g. your LAN IP on port 32400) and X-Plex-Token.',
      'Plex tells an address and token only what belongs to that account. For everyone in your Plex Home, switch to Read database file and point to com.plexapp.plugins.library.db (read-only).',
      'Smart playlists come over only by address, as regular playlists.',
      '10-point Plex ratings automatically convert to Octo 1-5 stars.',
    ],
    jellyfin: [
      'In Jellyfin Dashboard > API Keys, create a key for Octo and paste your server URL + key.',
      "Octo reads every person's playlists, favorites, ratings and plays, and changes nothing in Jellyfin.",
      'Already shut down Jellyfin? Switch to Read database file and point to jellyfin.db (10.11 or later) or library.db (earlier, with jellyfin.db next to it).',
    ],
    emby: [
      'In Emby Settings > API Keys, create a read key and enter your server URL on the left.',
      'Octo imports playlists, favorites, and play counts cleanly across all users.',
      'Already shut down Emby? Switch to Read database file and point to library.db, with users.db next to it.',
    ],
    'open-subsonic': [
      'Works with Subsonic, Airsonic-Advanced, Gonic, Ampache, and LMS.',
      'Enter your server URL, username, and password to pull playlists, starred music, and radio stations.',
      'Octo uses standard salted Subsonic token authentication and never changes anything on the remote server.',
    ],
    'youtube-music': [
      'Fastest: Paste any public or unlisted YouTube or YouTube Music playlist URL on the left.',
      'Private playlists or likes: Use TuneMyMusic Export below or drop a Google Takeout ZIP / music-library-songs.csv.',
      'Missing tracks stream immediately via YouTube and can optionally upgrade to owned FLAC in the background.',
    ],
    'apple-music': [
      'In Apple Music or iTunes desktop, choose File > Library > Export Library... to save Library.xml.',
      'Drop Library.xml on the left to keep playlists, 5-star ratings, Loved tracks, and play counts.',
      'On phone only? Click Export via TuneMyMusic below or drop your Apple Data & Privacy ZIP.',
    ],
    spotify: [
      'One public playlist: paste its Spotify link. Octo reads every song on it, with no sign-in.',
      'Private playlists and liked songs: Click Export via TuneMyMusic below and drop the downloaded CSV here.',
      'Full account archive: Drop your Spotify Privacy Export ZIP (YourLibrary.json, Playlist1.json, StreamingHistory).',
    ],
    tidal: [
      'Click Export via TuneMyMusic below (or export from Soundiiz) to save your playlists and favorites as CSV.',
      'Drop the CSV or JSON file on the left; ISRC tags match your local FLACs instantly.',
      'Tracks not on disk stay playable via YouTube and can queue for lossless acquisition in one click.',
    ],
    qobuz: [
      'Click Export via TuneMyMusic below (or export from Soundiiz) to save your Qobuz playlists as CSV.',
      'Drop the CSV or JSON file on the left; ISRC tags match your local FLACs with near-100% precision.',
      'Missing songs stay streamable immediately with zero empty playlist holes.',
    ],
    'last-fm': [
      'Drop an offline Last.fm CSV or JSON export (for example from lastfmstats or scrobble-export).',
      'Octo deduplicates timestamps automatically so re-running an import never double-counts plays.',
      'Matched listens update your Octo play history and loved tracks cleanly.',
    ],
    'listen-brainz': [
      'Enter your ListenBrainz username on the left to pull your recent listens and loved tracks with no API key.',
      'Have 100,000+ historical listens? Drop your ListenBrainz export ZIP/JSONL for an instant offline import.',
      'MusicBrainz Recording IDs match directly against your local Octo library.',
    ],
    'playlist-files': [
      'Drop one or more M3U, M3U8, PLS, XSPF, CSV, or TXT playlist files at once.',
      'Octo matches file paths first (even across Windows/Linux folders), then falls back to title and artist.',
      'Unmatched entries can stream immediately or queue for background download.',
    ],
  };

  function fmtBytes(n) {
    const b = Number(n || 0);
    if (b < 1024) return `${b} B`;
    if (b < 1024 * 1024) return `${(b / 1024).toFixed(1)} KB`;
    return `${(b / (1024 * 1024)).toFixed(1)} MB`;
  }

  function arrayBufferToBase64(buf) {
    const bytes = new Uint8Array(buf);
    let binary = '';
    const chunk = 0x8000;
    for (let i = 0; i < bytes.length; i += chunk) {
      binary += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
    }
    return btoa(binary);
  }

  function summarizeUniversalPreviewKpis(preview, opts) {
    const ms = preview?.matchSummary || {};
    const plCount = (preview?.playlists || []).length;
    const preScanVerified = Boolean(opts?.preScanVerified);
    return [
      preScanVerified
        ? { label: 'Ready to bind', value: fmtNum(ms.total), sub: 'Verified on disk, binds after first scan' }
        : { label: 'Matched in library', value: fmtNum(ms.matchedTotal), sub: `${Number(ms.matchPct || 0).toFixed(1)}% of ${fmtNum(ms.total)} tracks` },
      preScanVerified
        ? { label: 'Not on disk yet', value: '0', sub: 'Verified in Octo music folder' }
        : { label: 'Not on disk yet', value: fmtNum(ms.unmatched), sub: ms.unmatched > 0 ? 'Playable immediately via YouTube' : 'Every track already owned' },
      { label: 'Close matches', value: fmtNum(ms.ambiguous), sub: ms.ambiguous > 0 ? 'Flagged for quick review' : 'Zero ambiguous tracks' },
      { label: 'Playlists', value: fmtNum(plCount), sub: plCount === 1 ? '1 playlist ready' : `${fmtNum(plCount)} playlists ready` },
      { label: 'Favorites & ratings', value: fmtNum(preview?.annotationsCount), sub: 'Hearts, stars, and play counts' },
      { label: 'Play history', value: fmtNum(preview?.playEventsCount), sub: `${fmtNum(preview?.radiosCount)} radio stations` },
    ];
  }

  function summarizeUniversalReportKpis(report) {
    const r = report || {};
    const totalPl = Number(r.playlistsImported || 0) + Number(r.playlistsMerged || 0) + Number(r.smartPlaylistsImported || 0);
    return [
      { label: 'Owned matched', value: fmtNum(r.ownedMatched), sub: 'Bound straight to local files' },
      { label: 'Streaming now', value: fmtNum(r.streamingHybridTracks), sub: 'Playable today with zero holes' },
      { label: 'Queued to acquire', value: fmtNum(r.queuedToAcquire), sub: 'Upgrades to local FLAC in place' },
      { label: 'Playlists', value: fmtNum(totalPl), sub: `${fmtNum(r.playlistsImported)} created · ${fmtNum(r.playlistsMerged)} merged` },
      { label: 'Favorites & ratings', value: fmtNum(Number(r.annotationsImported || 0) + Number(r.pendingFavoritesSaved || 0)), sub: `${fmtNum(r.pendingFavoritesSaved)} durable pending hearts` },
      { label: 'History & radios', value: fmtNum(Number(r.playEventsImported || 0) + Number(r.radiosImported || 0)), sub: `${fmtNum(r.playEventsImported)} listens · ${fmtNum(r.radiosImported)} radios` },
    ];
  }

  function alsoCameAcross(report) {
    const parts = [
      [report?.bookmarksImported, 'bookmark', 'bookmarks'],
      [report?.playQueuesImported, 'play queue', 'play queues'],
    ]
      .filter(([count]) => Number(count || 0) > 0)
      .map(([count, one, many]) => countOf(count, one, many));
    const dated = [
      [report?.songsDated, 'song', 'songs'],
      [report?.albumsDated, 'album', 'albums'],
    ]
      .filter(([count]) => Number(count || 0) > 0)
      .map(([count, one, many]) => countOf(count, one, many));
    if (dated.length) parts.push(`the dates you added ${joinNames(dated)}`);
    return parts.length ? `Also came across: ${joinNames(parts)}.` : '';
  }

  function mountUniversalHub({
    doc,
    api,
    toast,
    onModeSwitched,
    onStateChange,
    navCardEl,
    dbPathInput,
    beginLiveMigrationProgress,
    startRestartHandoff,
    onSwitchRequested,
    cancelHandoff,
    cancelProgress,
    resolvePlayerUrl,
  }) {
    const hubEl = doc.getElementById('move-to-octo-hub');
    if (!hubEl) return null;

    const pills = [
      doc.getElementById('umig-pill-1'),
      doc.getElementById('umig-pill-2'),
      doc.getElementById('umig-pill-3'),
      doc.getElementById('umig-pill-4'),
    ];
    const step1El = doc.getElementById('umig-step-1');
    const step2El = doc.getElementById('umig-step-2');
    const step3El = doc.getElementById('umig-step-3');
    const step4El = doc.getElementById('umig-step-4');
    const groupsEl = doc.getElementById('umig-source-groups');
    const errorEl = doc.getElementById('umig-error');
    const hybridStripEl = doc.getElementById('umig-hybrid-strip');
    const hybridMetaEl = doc.getElementById('umig-hybrid-meta');
    const hybridOwnedBar = doc.getElementById('umig-hybrid-owned-bar');
    const hybridStreamBar = doc.getElementById('umig-hybrid-stream-bar');
    const reconcileBtn = doc.getElementById('umig-reconcile-btn');
    const backToHubBtn = doc.getElementById('mig-back-to-hub-btn');

    const hState = {
      step: 1,
      sources: DEFAULT_SOURCES.slice(),
      detectedPaths: [],
      users: [],
      targetUser: '',
      ownServerMode: true,
      librarySongCount: 0,
      tricklePerHour: 12,
      selectedSource: null,
      inputMode: 'api',
      uploadedFiles: [], // [{ name, size, contentBase64 }]
      preview: null,
      report: null,
      hybridData: null,
      acquireMissing: false,
      hybridStream: true,
      hadWalWarning: false,
      pathPrefixFrom: '',
      pathPrefixTo: '',
      lastMusicFilesStatus: null,
      handoffView: null,
      handoffActiveMode: false,
      handoffReady: false,
      handoffPlayerHref: '/player/',
      handoffReadySummary: '',
    };

    function setHubError(msg) {
      if (!errorEl) return;
      errorEl.textContent = msg || '';
      errorEl.hidden = !msg;
    }

    function syncHybridStripVisibility() {
      if (!hybridStripEl) return;
      const owned = Number(hState.hybridData?.ownedCount || 0);
      const streaming = Number(hState.hybridData?.streamingCount || 0);
      const total = owned + streaming;
      // Hide the upgrade progress strip while Step 4 celebration is shown so the hero + Open Web Player CTA stay above the fold.
      hybridStripEl.hidden = total <= 0 || hState.step === 4;
    }

    function setHubStep(n) {
      hState.step = n;
      if (n === 1 && navCardEl) navCardEl.hidden = true;
      if (step1El) step1El.hidden = n !== 1;
      if (step2El) step2El.hidden = n !== 2;
      if (step3El) step3El.hidden = n !== 3;
      if (step4El) step4El.hidden = n !== 4;
      pills.forEach((p, idx) => {
        if (!p) return;
        const stepNum = idx + 1;
        p.classList.toggle('is-active', stepNum === n);
        p.classList.toggle('is-done', stepNum < n);
      });
      syncHybridStripVisibility();
      onStateChange?.();
      const isNarrow = typeof root.innerWidth === 'number' && root.innerWidth <= 760;
      if (n === 3 && isNarrow && step3El && typeof step3El.scrollIntoView === 'function') {
        step3El.scrollIntoView({ block: 'start', behavior: 'auto' });
      } else if (n > 1 && typeof hubEl.getBoundingClientRect === 'function' && typeof hubEl.scrollIntoView === 'function') {
        const rect = hubEl.getBoundingClientRect();
        if (rect && rect.top < 120) {
          hubEl.scrollIntoView({ block: 'start', behavior: 'smooth' });
        }
      }
    }

    function renderHybridStrip(hybrid) {
      hState.hybridData = hybrid || null;
      if (!hybridStripEl) return;
      const owned = Number(hybrid?.ownedCount || 0);
      const streaming = Number(hybrid?.streamingCount || 0);
      const total = owned + streaming;
      if (total <= 0) {
        hybridStripEl.hidden = true;
        return;
      }
      syncHybridStripVisibility();
      const ownedPct = Math.round((owned / total) * 100);
      if (hybridMetaEl) {
        hybridMetaEl.textContent = `${fmtNum(owned)} of ${fmtNum(total)} streaming tracks upgraded to local files · ${fmtNum(streaming)} still streaming`;
      }
      if (hybridOwnedBar) hybridOwnedBar.style.width = `${ownedPct}%`;
      if (hybridStreamBar) hybridStreamBar.style.width = `${100 - ownedPct}%`;
    }

    function renderSourcePicker() {
      if (!groupsEl) return;
      const groups = [
        { key: 'servers', title: 'Self-hosted music servers' },
        { key: 'streaming', title: 'Streaming platforms' },
        { key: 'history', title: 'Listening history & playlist files' },
      ];
      groupsEl.innerHTML = groups.map((g) => {
        const groupSources = hState.sources.filter((s) => s.group === g.key);
        const cards = groupSources
          .map((s) => `
            <button type="button" class="mig-source-card" data-pick-source="${esc(s.kind)}" style="--brand-accent:${esc(s.brandAccent || 'var(--accent)')}">
              <div class="mig-source-top">
                <span class="mig-source-logo"><svg aria-hidden="true"><use href="#${esc(s.iconId)}"/></svg></span>
                <span class="mig-source-name">${esc(s.name)}</span>
              </div>
              <div class="mig-source-pills">
                ${(s.pills || []).map((pill) => `<span class="mig-source-pill">${esc(pill)}</span>`).join('')}
              </div>
            </button>`)
          .join('');
        return `<div class="mig-group"><h4 class="mig-group-title">${esc(g.title)}</h4><div class="mig-source-grid" data-count="${groupSources.length}">${cards}</div></div>`;
      }).join('');
    }

    function openSourceStep2(source) {
      hState.selectedSource = source;
      hState.peopleChoices = null;
      hState.uploadedFiles = [];
      hState.hadWalWarning = false;
      hState.pathPrefixFrom = '';
      hState.pathPrefixTo = '';
      hState.lastMusicFilesStatus = null;
      setHubError('');

      if (source.kind === 'navidrome') {
        hubEl.hidden = true;
        if (navCardEl) navCardEl.hidden = false;
        const detected = hState.detectedPaths.find((d) => d.kind === 'navidrome');
        if (detected && dbPathInput && !dbPathInput.value.trim()) {
          dbPathInput.value = detected.path;
        }
        onStateChange?.();
        return;
      }

      if (navCardEl) navCardEl.hidden = true;
      hubEl.hidden = false;
      hState.inputMode = (source.inputModes || ['file'])[0];
      renderStep2();
      setHubStep(2);
    }

    function renderStep2() {
      const s = hState.selectedSource;
      if (!s || !step2El) return;
      const detected = hState.detectedPaths.filter((d) => d.kind === s.kind);
      const hasDual = s.inputModes.includes('api') && s.inputModes.includes('db');
      const showApi = s.inputModes.includes('api') && (!hasDual || hState.inputMode === 'api');
      const showDb = s.inputModes.includes('db') && (!hasDual || hState.inputMode === 'db');
      const showUrl = s.inputModes.includes('url');
      const showFile = s.inputModes.includes('file');
      const guideSteps = SOURCE_GUIDES[s.kind] || [];

      step2El.innerHTML = `
        <div class="mig-review-head">
          <div style="display:flex;align-items:center;gap:12px">
            <span class="mig-source-logo"><svg aria-hidden="true"><use href="#${esc(s.iconId)}"/></svg></span>
            <div>
              <div style="font-size:15px;font-weight:650;color:var(--ink)">Move from ${esc(s.name)}</div>
              <div style="font-size:12px;color:var(--ink-2)">Read-only on ${esc(s.name)} · automatic safety snapshot before saving</div>
            </div>
          </div>
          <button type="button" class="btn btn-ghost btn-sm" id="umig-back-1">All sources</button>
        </div>

        <div class="mig-connect-grid">
          <div class="mig-connect-main">
            ${hasDual ? `
              <div class="mig-mode-seg" role="tablist">
                <button type="button" class="mig-mode-btn${hState.inputMode === 'api' ? ' is-active' : ''}" data-umig-mode="api">Connect to server</button>
                <button type="button" class="mig-mode-btn${hState.inputMode === 'db' ? ' is-active' : ''}" data-umig-mode="db">Read database file</button>
              </div>` : ''}

            ${showDb ? `
              ${detected.length ? `
                <div class="mig-detected-chips">
                  ${detected.map((d) => `<button type="button" class="mig-detected-chip" data-fill-db="${esc(d.path)}">Detected: ${esc(d.label)} (Use)</button>`).join('')}
                </div>` : ''}
              <div class="mig-field">
                <label class="mig-label" for="umig-db-path">Path to ${esc(s.name)} database</label>
                <input class="set-input" id="umig-db-path" type="text" autocomplete="off" spellcheck="false" placeholder="${s.kind === 'plex' ? '/plex/Plug-in Support/Databases/com.plexapp.plugins.library.db' : '/jellyfin/data/jellyfin.db'}" />
              </div>` : ''}

            ${showApi ? `
              ${s.kind !== 'listen-brainz' ? `
                <div class="mig-field">
                  <label class="mig-label" for="umig-server-url">Server URL</label>
                  <input class="set-input" id="umig-server-url" type="text" autocomplete="off" placeholder="${s.kind === 'plex' ? 'http://192.168.1.10:32400' : 'http://192.168.1.10:8096'}" />
                </div>` : ''}
              ${s.kind === 'plex' || s.kind === 'jellyfin' || s.kind === 'emby' ? `
                <div class="mig-field">
                  <label class="mig-label" for="umig-api-token">${s.kind === 'plex' ? 'X-Plex-Token' : 'API Key'}</label>
                  <div class="mig-secret-wrap">
                    <input class="set-input" id="umig-api-token" type="password" autocomplete="off" placeholder="Paste your token or API key" />
                    <button type="button" class="mig-secret-toggle" data-target="umig-api-token" aria-pressed="false">Show</button>
                  </div>
                </div>` : ''}
              ${s.kind === 'open-subsonic' || s.kind === 'listen-brainz' ? `
                <div class="mig-field-grid">
                  <div class="mig-field">
                    <label class="mig-label" for="umig-username">Username</label>
                    <input class="set-input" id="umig-username" type="text" autocomplete="off" placeholder="Your ${esc(s.name)} username" />
                  </div>
                  ${s.kind === 'open-subsonic' ? `
                    <div class="mig-field">
                      <label class="mig-label" for="umig-password">Password</label>
                      <div class="mig-secret-wrap">
                        <input class="set-input" id="umig-password" type="password" autocomplete="off" placeholder="Password" />
                        <button type="button" class="mig-secret-toggle" data-target="umig-password" aria-pressed="false">Show</button>
                      </div>
                    </div>` : ''}
                </div>` : ''}
              <div style="display:flex;align-items:center;gap:10px;flex-wrap:wrap">
                <button type="button" class="btn btn-ghost btn-sm" id="umig-test-conn">Test connection</button>
                <div id="umig-probe-result" hidden></div>
              </div>` : ''}

            ${showUrl ? `
              <div class="mig-field">
                <label class="mig-label" for="umig-playlist-url">Paste a public or unlisted playlist link</label>
                <input class="set-input" id="umig-playlist-url" type="text" autocomplete="off" placeholder="${s.kind === 'youtube-music' ? 'Paste YouTube or YouTube Music playlist URL (?list=...)' : 'Paste public Spotify playlist link'}" />
              </div>` : ''}

            ${showFile ? `
              <label class="mig-dropzone" id="umig-dropzone">
                <input type="file" id="umig-file-input" multiple hidden accept=".zip,.xml,.plist,.json,.jsonl,.csv,.m3u,.m3u8,.pls,.xspf,.txt" />
                <span class="mig-dropzone-icon" aria-hidden="true">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="17 8 12 3 7 8"/><line x1="12" y1="3" x2="12" y2="15"/></svg>
                </span>
                <div class="mig-dropzone-title">Drop exported files here or click to browse</div>
                <div class="mig-dropzone-sub">Supports ZIP, Library.xml, TuneMyMusic / Soundiiz CSV, JSON, M3U8, PLS, XSPF, and TXT (up to 64 MB)</div>
              </label>
              <div class="mig-file-chips" id="umig-file-chips"></div>` : ''}

            ${s.kind === 'plex' ? `
              <div class="mig-switch-row">
                <div class="mig-switch-text">
                  <div class="mig-switch-title">Treat 4.5-5 star Plex ratings as Loved favorites</div>
                  <div class="mig-switch-desc">Maps Plexamp top ratings straight to Octo hearts alongside 5-star ratings.</div>
                </div>
                <label class="switch"><input type="checkbox" id="umig-plex-love" checked /><span class="sw-track"></span><span class="sw-thumb"></span></label>
              </div>` : ''}

            ${hState.users.length > 1 ? `
              <div class="mig-field">
                <label class="mig-label" for="umig-step2-target-user">Import into Octo account</label>
                <select class="set-input" id="umig-step2-target-user">
                  ${hState.users.map((u) => `<option value="${esc(u)}"${u === hState.targetUser ? ' selected' : ''}>${esc(u)}</option>`).join('')}
                </select>
              </div>` : ''}
          </div>

          <aside class="mig-guide-card">
            <h4>Where do I get this?</h4>
            <ol class="mig-guide-list">
              ${guideSteps.map((line) => `<li>${esc(line)}</li>`).join('')}
            </ol>
            ${s.tunemymusicUrl ? `
              <div style="padding-top:6px;border-top:1px solid var(--hairline)">
                <a class="btn btn-ghost btn-sm" href="${esc(s.tunemymusicUrl)}" target="_blank" rel="noopener">Export ${esc(s.name)} via TuneMyMusic</a>
              </div>` : ''}
          </aside>
        </div>

        <div class="mig-actions">
          <span class="mig-status-note" id="umig-step2-status" aria-live="polite"></span>
          <div class="mig-actions-group">
            <button type="button" class="btn btn-ghost" id="umig-cancel-2">Back</button>
            <button type="button" class="btn btn-primary" id="umig-scan-btn">Scan &amp; preview</button>
          </div>
        </div>`;

      renderFileChips();
    }

    function renderFileChips() {
      const box = doc.getElementById('umig-file-chips');
      if (!box) return;
      box.innerHTML = hState.uploadedFiles
        .map((f, i) => `<span class="mig-file-chip"><span class="mig-file-dot" aria-hidden="true"></span><span>${esc(f.name)} (${esc(fmtBytes(f.size))})</span><button type="button" data-rm-file="${i}" aria-label="Remove file">&times;</button></span>`)
        .join('');
    }

    const MAX_CLIENT_UPLOAD_BYTES = 64 * 1024 * 1024;

    async function addBrowserFiles(fileList) {
      const arr = Array.from(fileList || []);
      if (arr.length > 0) {
        hState.pathPrefixFrom = '';
        hState.pathPrefixTo = '';
        hState.lastMusicFilesStatus = null;
      }
      let totalSize = hState.uploadedFiles.reduce((acc, f) => acc + Number(f.size || 0), 0);
      for (const file of arr) {
        if (totalSize + Number(file.size || 0) > MAX_CLIENT_UPLOAD_BYTES) {
          setHubError(`'${file.name}' pushes the upload past the 64 MB safety limit. Split into smaller exports.`);
          continue;
        }
        try {
          const buf = await file.arrayBuffer();
          totalSize += Number(file.size || 0);
          hState.uploadedFiles.push({
            name: file.name,
            size: file.size,
            contentBase64: arrayBufferToBase64(buf),
          });
        } catch (_) {
          toast(`Could not read ${file.name}.`);
        }
      }
      renderFileChips();
    }

    function peopleToPlace() {
      const people = Array.isArray(hState.preview?.people) ? hState.preview.people : [];
      return people.length > 1 ? people : [];
    }

    function peopleSourceName() {
      return String(hState.selectedSource?.name || 'the old server').split(' / ')[0];
    }

    function octoAccounts() {
      return hState.users.length || !hState.targetUser ? hState.users : [hState.targetUser];
    }

    function playlistComesOver(owner) {
      const named = owner && peopleToPlace().some((person) => person.name === owner);
      return !named || Boolean(hState.peopleChoices?.[owner]);
    }

    function choosePerson(name, account) {
      hState.peopleChoices = { ...hState.peopleChoices, [name]: account };
      for (const row of Array.from(step3El.querySelectorAll('[data-umig-person-row]'))) {
        row.classList.toggle('is-off', !hState.peopleChoices[row.dataset.umigPersonRow]);
      }
      const rows = Array.from(step3El.querySelectorAll('[data-umig-pl-owner]'));
      for (const row of rows) row.hidden = !playlistComesOver(row.dataset.umigPlOwner);
      const coming = rows.filter((row) => !row.hidden).length;
      const title = doc.getElementById('umig-pl-title');
      if (title) title.textContent = `Playlists to import (${coming})`;
      const group = doc.getElementById('umig-pl-group');
      if (group) group.hidden = coming === 0;
      showPeopleNote();
    }

    function showPeopleNote() {
      const noteEl = doc.getElementById('umig-people-note');
      const note = peopleChoiceNote(peopleToPlace(), hState.peopleChoices || {}, peopleSourceName());
      if (noteEl) {
        noteEl.textContent = note.text;
        noteEl.classList.toggle('is-warn', note.warn);
      }
      const moreEl = doc.getElementById('umig-people-more');
      if (moreEl) moreEl.hidden = !needsMoreAccounts(peopleToPlace(), hState.peopleChoices || {}, octoAccounts());
      return note;
    }

    function offerNewAccounts(before) {
      const pickerEl = doc.getElementById('umig-people');
      const added = hState.users.filter((name) => !before.includes(name));
      if (!added.length || !pickerEl || hState.step !== 3) return;
      const people = peopleToPlace();
      const choices = { ...hState.peopleChoices };
      for (const { name } of people) {
        if (!choices[name]) choices[name] = added.find((account) => account.toLowerCase() === name.toLowerCase()) || '';
      }
      pickerEl.outerHTML = renderPeoplePickerMarkup({
        people,
        accounts: octoAccounts(),
        choices,
        sourceName: peopleSourceName(),
        iconId: hState.selectedSource?.iconId,
      });
      for (const { name } of people) choosePerson(name, choices[name]);
    }

    function renderStep3() {
      const p = hState.preview;
      const s = hState.selectedSource;
      if (!p || !s || !step3El) return;

      const ms = p.matchSummary || {};
      const total = Math.max(1, Number(ms.total || 0));
      const matchedPct = Math.round(((ms.matchedTotal || 0) / total) * 100);
      const ambigPct = Math.round(((ms.ambiguous || 0) / total) * 100);
      const unmPct = Math.max(0, 100 - matchedPct - ambigPct);
      const notOwnedCount = Number(ms.unmatched || 0) + Number(ms.ambiguous || 0);
      const hasNotOwned = notOwnedCount > 0;
      const estHours = Math.max(1, Math.ceil(notOwnedCount / Math.max(1, p.tricklePerHour || 12)));
      const ambigSamples = Array.isArray(p.ambiguousSamples) ? p.ambiguousSamples : [];
      const isPreScanVerified = Boolean(
        s.isServer &&
        Number(p.librarySongCount) === 0 &&
        p.musicFiles?.status === 'verified',
      );

      const mfStatus = p.musicFiles?.status || null;
      const filesJustVerified =
        Boolean(hState.lastMusicFilesStatus) &&
        hState.lastMusicFilesStatus !== 'verified' &&
        hState.lastMusicFilesStatus !== 'not_applicable' &&
        mfStatus === 'verified';
      hState.lastMusicFilesStatus = mfStatus;
      if (filesJustVerified) {
        toast('Music files verified in place. Ready to import.', 'ok');
      }

      const musicFilesHtml = renderMusicFilesPreflightMarkup(p.musicFiles, {
        sourceName: s.name,
        isServer: Boolean(s.isServer),
        recheckBtnId: 'umig-files-recheck-btn',
        applyRemapBtnId: 'umig-files-apply-remap-btn',
      });

      hState.hybridStream = !isPreScanVerified;
      hState.acquireMissing = !isPreScanVerified && p.onboardingMode === 'collector_diff' && hasNotOwned;

      const onboardingHtml = isPreScanVerified
        ? `
            <div class="mig-reassurance is-verified-prescan">
              <svg class="icon" aria-hidden="true"><use href="#i-check-circle"/></svg>
              <span id="umig-reassure-text">Your music files are verified on disk and will bind automatically as soon as Octo finishes its first scan after restart.</span>
            </div>`
        : !hasNotOwned
          ? ''
          : p.onboardingMode === 'streaming_zero_local'
          ? `
            <div class="mig-group">
              <div class="mig-group-title">Zero-Wait Onboarding (0 local files needed)</div>
              <div class="mig-onboard-grid">
                <button type="button" class="mig-onboard-card${!hState.acquireMissing ? ' is-selected' : ''}" data-onboard-choice="stream">
                  <span class="mig-onboard-radio" aria-hidden="true"></span>
                  <div class="mig-onboard-head">
                    <div class="mig-onboard-title">Stream Immediately</div>
                    <span class="mig-onboard-tag">Instant · 0 disk</span>
                  </div>
                  <div class="mig-onboard-desc">Every playlist and Liked Song plays right away via Octo's YouTube streaming layer. Nothing downloads until you heart a track.</div>
                </button>
                <button type="button" class="mig-onboard-card${hState.acquireMissing ? ' is-selected' : ''}" data-onboard-choice="hybrid-acquire">
                  <span class="mig-onboard-radio" aria-hidden="true"></span>
                  <div class="mig-onboard-head">
                    <div class="mig-onboard-title">Stream Now + Gradually Build My Owned Library</div>
                    <span class="mig-onboard-tag">Recommended</span>
                  </div>
                  <div class="mig-onboard-desc" id="umig-onboard-acquire-desc">Play everything today via YouTube while Octo gently acquires all ${fmtNum(notOwnedCount)} tracks (~${estHours}h at ${p.tricklePerHour}/hr) and upgrades each entry to local FLAC in place.</div>
                </button>
              </div>
            </div>`
          : `
            <div class="mig-reassurance">
              <svg class="icon" aria-hidden="true"><use href="#i-check-circle"/></svg>
              <span id="umig-reassure-text">All ${fmtNum(ms.matchedTotal)} local songs bind straight to your owned files. The remaining ${fmtNum(notOwnedCount)} tracks stay playable via YouTube so your playlists have zero empty holes.</span>
            </div>
            <div class="mig-switch-row">
              <div class="mig-switch-text">
                <div class="mig-switch-title" id="umig-acquire-title">Curate &amp; acquire the missing diff (${fmtNum(notOwnedCount)} tracks)</div>
                <div class="mig-switch-desc">Queues only missing tracks via your Soulseek / Lidarr pipeline (~${estHours}h at ${p.tricklePerHour}/hr) and upgrades each playlist entry to local FLAC automatically as files land.</div>
              </div>
              <label class="switch"><input type="checkbox" id="umig-acquire-toggle"${hState.acquireMissing ? ' checked' : ''} /><span class="sw-track"></span><span class="sw-thumb"></span></label>
            </div>
            <div class="mig-switch-row">
              <div class="mig-switch-text">
                <div class="mig-switch-title">Keep missing tracks streamable via YouTube until downloaded</div>
                <div class="mig-switch-desc">Keeps every imported playlist 100% playable immediately with zero dead gaps.</div>
              </div>
              <label class="switch"><input type="checkbox" id="umig-hybrid-toggle" checked /><span class="sw-track"></span><span class="sw-thumb"></span></label>
            </div>`;

      const ambigReviewHtml = ambigSamples.length
        ? `
          <details class="mig-review-disclosure">
            <summary>Review ${fmtNum(ambigSamples.length)} close matches (optional)</summary>
            <div class="mig-ambig-list">
              ${ambigSamples.map((row) => `
                <div class="mig-ambig-row">
                  <div class="mig-ambig-src">
                    <div class="mig-ambig-title">${esc(row.importedTitle)}</div>
                    <div class="mig-ambig-artist">${esc(row.importedArtist)}</div>
                  </div>
                  <select class="set-input mig-ambig-select" data-umig-override="${esc(row.trackIdx)}">
                    <option value="">Leave unmatched (stream via YouTube)</option>
                    ${(row.candidates || []).map((c) => `
                      <option value="${esc(c.songId)}">${esc(c.artist)} - ${esc(c.title)} (${esc((c.suffix || '').toUpperCase())}, ${Math.round((c.score || 0) * 100)}%)</option>`).join('')}
                  </select>
                </div>`).join('')}
            </div>
          </details>`
        : '';

      const people = peopleToPlace();
      const accounts = octoAccounts();
      if (people.length) {
        const kept = hState.peopleChoices;
        const defaults = defaultPeopleChoices(people, accounts, hState.targetUser);
        hState.peopleChoices = Object.fromEntries(
          people.map(({ name }) => [name, kept && name in kept ? kept[name] : defaults[name]])
        );
      }
      const peopleHtml = people.length
        ? renderPeoplePickerMarkup({
            people,
            accounts,
            choices: hState.peopleChoices,
            sourceName: peopleSourceName(),
            iconId: s.iconId,
          })
        : '';

      const switchModeHtml = !hState.ownServerMode && s.isServer
        ? `
          <div class="mig-switch-row">
            <div class="mig-switch-text">
              <div class="mig-switch-title">Switch Octo to its own music server after the import</div>
              <div class="mig-switch-desc">${esc(SWITCH_ROW_DESC)}</div>
            </div>
            <label class="switch"><input type="checkbox" id="umig-switch-octo" checked /><span class="sw-track"></span><span class="sw-thumb"></span></label>
          </div>`
        : '';

      const matchedCount = Number(ms.matchedTotal || 0);
      const matchedBadgeHtml = isPreScanVerified
        ? `<span class="mig-badge ok" id="umig-matched-badge">Files verified on disk · ${fmtNum(ms.total)} tracks</span>`
        : p.onboardingMode === 'streaming_zero_local' && matchedCount === 0
          ? `<span class="mig-badge" id="umig-matched-badge">Zero-Wait ready · ${fmtNum(ms.total)} tracks</span>`
          : `<span class="mig-badge${matchedCount > 0 ? ' ok' : ''}" id="umig-matched-badge">Matched ${fmtNum(matchedCount)} / ${fmtNum(ms.total)} in ${fmtNum(ms.elapsedMs)} ms</span>`;

      const filesHeaderBadgeHtml = isPreScanVerified
        ? '<span class="mig-badge">Binds on first scan</span>'
        : mfStatus === 'verified'
          ? '<span class="mig-badge ok">Files verified</span>'
          : p.musicFiles?.doNotDeleteSourceWarning
            ? '<span class="mig-badge warn">Music folder check</span>'
            : '';

      const { walWarnings, otherWarnings } = classifyMigrationWarnings(p.warnings);
      const hasWal = walWarnings.length > 0;
      const walResolved = hState.hadWalWarning && !hasWal;
      hState.hadWalWarning = hasWal;
      if (walResolved) {
        toast(`${s.name} is paused and flushed. Ready for a clean import.`, 'ok');
      }
      const isCalmWalOnly = hasWal && otherWarnings.length === 0;
      const serviceSlug = SERVICE_SLUGS[s.kind] || s.kind;
      const walHelpHtml = hasWal
        ? `
          <p class="mig-wal-note">Your live database is safe. Octo already read a private copy including its active <code>-wal</code> journal and never modifies ${esc(s.name)}'s folder. Pausing ${esc(s.name)} first is optional and only flushes plays or stars from the last minute. If nobody is listening right now, you can import safely as-is.</p>
          ${renderPauseServerHelpMarkup(s.name, serviceSlug)}`
        : '';
      const warningsHtml = hasWal || otherWarnings.length
        ? `
          <div class="mig-warn-box${isCalmWalOnly ? ' is-calm' : ''}">
            <div class="mig-warn-head">
              <svg class="icon" aria-hidden="true"><use href="#${isCalmWalOnly ? 'i-info-fill' : 'i-warning'}"/></svg>
              <span>${isCalmWalOnly ? `${esc(s.name)} is still running (safe to continue)` : 'Notes before importing'}</span>
              ${hasWal ? '<button type="button" class="btn btn-ghost btn-sm mig-warn-head-action" id="umig-wal-reinspect-btn">Re-inspect now</button>' : ''}
            </div>
            ${otherWarnings.length ? `<ul class="mig-bullet-list">${otherWarnings.map((w) => `<li>${esc(w)}</li>`).join('')}</ul>` : ''}
            ${walHelpHtml}
          </div>`
        : '';

      step3El.innerHTML = `
        <div class="mig-review-head">
          <div style="display:flex;align-items:center;gap:12px">
            <span class="mig-source-logo"><svg aria-hidden="true"><use href="#${esc(s.iconId)}"/></svg></span>
            <div>
              <div style="font-size:15px;font-weight:650;color:var(--ink)">${esc(p.sourceLabel)}</div>
              <div class="mig-review-badges" style="margin-top:4px">
                ${matchedBadgeHtml}
                ${!isPreScanVerified && notOwnedCount > 0 ? `<span class="mig-badge" id="umig-not-owned-badge">${fmtNum(notOwnedCount)} streaming / missing</span>` : ''}
                ${filesHeaderBadgeHtml}
                ${walResolved ? '<span class="mig-badge ok">Flushed and ready</span>' : ''}
              </div>
            </div>
          </div>
          <button type="button" class="btn btn-ghost btn-sm" id="umig-change-input">Change input</button>
        </div>

        <div class="mig-hybrid-bar-card">
          ${isPreScanVerified ? `
            <div class="mig-hybrid-head">
              <span class="mig-hybrid-title">Music library ready for first scan</span>
              <span class="mig-hybrid-meta">Files verified on disk · binds automatically after restart</span>
            </div>
            <div class="mig-seg-bar">
              <div class="mig-seg-good" style="width:100%"></div>
            </div>` : `
            <div class="mig-hybrid-head">
              <span class="mig-hybrid-title">Library match accuracy</span>
              <span class="mig-hybrid-meta">${matchedPct}% owned · ${ambigPct}% close · ${unmPct}% not on disk</span>
            </div>
            <div class="mig-seg-bar">
              <div class="mig-seg-good" style="width:${matchedPct}%"></div>
              <div class="mig-seg-warn" style="width:${ambigPct}%"></div>
              <div class="mig-seg-accent" style="width:${unmPct}%"></div>
            </div>`}
        </div>

        ${musicFilesHtml}
        ${onboardingHtml}
        ${ambigReviewHtml}

        <div class="mig-kpi-grid">${renderKpiTiles(summarizeUniversalPreviewKpis(p, { preScanVerified: isPreScanVerified }))}</div>

        ${warningsHtml}

        ${peopleHtml}

        ${(p.playlists || []).length ? `
          <div class="mig-group" id="umig-pl-group"${p.playlists.some((pl) => playlistComesOver(pl.owner)) ? '' : ' hidden'}>
            <div class="mig-group-title" id="umig-pl-title">Playlists to import (${p.playlists.filter((pl) => playlistComesOver(pl.owner)).length})</div>
            <div class="mig-pl-list">
              ${p.playlists.map((pl) => `
                <label class="mig-pl-row" data-umig-pl-owner="${esc(pl.owner || '')}"${playlistComesOver(pl.owner) ? '' : ' hidden'}>
                  <span class="mig-pl-left">
                    <input type="checkbox" data-umig-pl="${esc(pl.id)}" checked />
                    <span class="mig-pl-name">${esc(pl.name)}${pl.owner ? ` <span class="mig-pl-owner">(${esc(pl.owner)})</span>` : ''}</span>
                  </span>
                  <span class="mig-pl-counts">${isPreScanVerified ? `${fmtNum(pl.trackCount)} ${Number(pl.trackCount) === 1 ? 'track' : 'tracks'} · binds on scan` : `${fmtNum(pl.matchedCount)} / ${fmtNum(pl.trackCount)} owned`}</span>
                </label>`).join('')}
            </div>
          </div>` : ''}

        ${hState.users.length > 1 && !people.length ? `
          <div class="mig-field">
            <label class="mig-label" for="umig-target-user">Import into Octo account</label>
            <select class="set-input" id="umig-target-user">
              ${hState.users.map((u) => `<option value="${esc(u)}"${u === hState.targetUser ? ' selected' : ''}>${esc(u)}</option>`).join('')}
            </select>
          </div>` : ''}

        <details class="mig-disclosure">
          <summary>Merge &amp; safety options (defaults: merge playlists, keep highest plays)</summary>
          <div class="mig-disclosure-body">
            <div class="mig-switch-row">
              <div class="mig-switch-text">
                <div class="mig-switch-title">Merge into existing playlists</div>
                <div class="mig-switch-desc">Appends newly matched tracks to same-name playlists instead of creating duplicates.</div>
              </div>
              <label class="switch"><input type="checkbox" id="umig-merge-pl" checked /><span class="sw-track"></span><span class="sw-thumb"></span></label>
            </div>
            <div class="mig-switch-row">
              <div class="mig-switch-text">
                <div class="mig-switch-title">Keep highest play count &amp; preserve existing ratings</div>
                <div class="mig-switch-desc">Safely merges listening history without overwriting ratings you already set in Octo.</div>
              </div>
              <label class="switch"><input type="checkbox" id="umig-keep-best" checked /><span class="sw-track"></span><span class="sw-thumb"></span></label>
            </div>
          </div>
        </details>
        ${switchModeHtml}

        <div class="mig-live-progress" id="umig-run-progress" hidden aria-live="polite"></div>

        <div class="mig-actions">
          <span class="mig-status-note" id="umig-step3-status" aria-live="polite">Automatic safety snapshot saved before writing.</span>
          <div class="mig-actions-group">
            <button type="button" class="btn btn-ghost" id="umig-back-2">Back</button>
            <button type="button" class="btn btn-primary" id="umig-run-btn">Start migration</button>
          </div>
        </div>`;
    }

    function buildUniversalDoneBadgesHtml(r, activeMode) {
      const modeBadge = r.switchedToOctoMode
        ? (activeMode
          ? '<span class="mig-badge ok">Octo mode active</span>'
          : `<span class="mig-badge is-next">${SWITCH_BADGE}</span>`)
        : '';
      return `
        ${r.preSnapshotTaken ? '<span class="mig-badge ok">Safety snapshot saved</span>' : ''}
        ${modeBadge}
        ${r.streamingHybridTracks > 0 ? `<span class="mig-badge ok">${fmtNum(r.ownedMatched + r.streamingHybridTracks)} playable now</span>` : ''}
        ${r.queuedToAcquire > 0 ? `<span class="mig-badge">${fmtNum(r.queuedToAcquire)} queued to acquire</span>` : ''}`;
    }

    function buildUniversalDoneCtaHtml(r, needsRestart, playerHref) {
      const csvBtn = r.unmatchedCount > 0
        ? `<button type="button" class="btn btn-ghost btn-sm" id="umig-download-csv" data-umig-csv-job="${esc(r.jobId)}">Download unmatched.csv</button>`
        : '';
      if (needsRestart) {
        return renderSwitchNextStepHtml('umig-restart-now-btn', `
          <button type="button" class="btn btn-ghost btn-sm" data-open-tab="users">Open Users</button>
          <button type="button" class="btn btn-ghost btn-sm" id="umig-import-another">Import another source</button>
          ${csvBtn}`);
      }
      return `<div class="mig-actions-group">
        <a class="btn btn-primary" href="${esc(playerHref || resolvePlayerUrl())}" target="_blank" rel="noopener">Open Web Player</a>
        ${r.switchedToOctoMode ? '<button type="button" class="btn btn-ghost btn-sm" data-open-tab="users">Open Users</button>' : ''}
        <button type="button" class="btn btn-ghost btn-sm" id="umig-import-another">Import another source</button>
        ${csvBtn}
      </div>`;
    }

    function renderStep4() {
      const r = hState.report;
      const s = hState.selectedSource;
      if (!r || !s || !step4El) return;
      const hasErrors = r.status === 'completed_with_errors' || (r.itemErrors || []).length > 0;
      const needsRestart = Boolean(r.switchedToOctoMode) && !hState.handoffReady;
      const handoffRunning = Boolean(hState.handoffView) && !hState.handoffReady;
      const headline = hState.handoffReady
        ? 'Octo is live'
        : hasErrors
          ? `Migration finished with ${(r.itemErrors || []).length || 'some'} items skipped`
          : needsRestart
            ? SWITCH_HEADLINE
            : `All set! Your ${s.name} music is now in Octo.`;
      const also = alsoCameAcross(r);
      const notes = r.notes || [];
      const forWhom = `${String(r.targetUsername || '').includes(',') ? 'accounts' : 'account'} <strong>${esc(r.targetUsername)}</strong>`;
      let summaryHtml = `Imported for ${forWhom}.${also ? ` ${esc(also)}` : ''}`;
      if (hState.handoffReady && hState.handoffReadySummary) {
        summaryHtml = esc(hState.handoffReadySummary);
      } else if (needsRestart) {
        const detailText = summarizeImportProgressDetail(r, true);
        const snapText = r.preSnapshotTaken ? ' A safety snapshot was saved first.' : '';
        summaryHtml = `Imported ${esc(detailText)} for ${forWhom}.${also ? ` ${esc(also)}` : ''}${snapText} ${esc(switchSummaryTail())}`;
      }
      const handoffHtml = hState.handoffView ? renderHandoffMarkup(hState.handoffView) : '';

      step4El.innerHTML = `
        <div class="mig-done-banner${hasErrors ? ' is-warn' : needsRestart ? ' is-next' : ''}">
          <div class="mig-done-head">
            <div class="mig-done-title">
              <span class="mig-done-medallion" aria-hidden="true">
                <svg class="icon" aria-hidden="true"><use href="#${hasErrors ? 'i-warning' : needsRestart ? 'i-arrows-clockwise' : 'i-check-circle'}"/></svg>
              </span>
              <span id="umig-done-headline">${esc(headline)}</span>
            </div>
            <div class="mig-review-badges" id="umig-done-badges">
              ${buildUniversalDoneBadgesHtml(r, hState.handoffActiveMode)}
            </div>
          </div>
          <p class="mig-done-text" id="umig-done-summary">${summaryHtml}</p>
          <div class="mig-done-cta-row" id="umig-done-cta-row"${handoffRunning ? ' hidden' : ''}>
            ${buildUniversalDoneCtaHtml(r, needsRestart, hState.handoffPlayerHref)}
          </div>
          <div class="mig-handoff-slot" id="umig-done-handoff"${hState.handoffView ? '' : ' hidden'}>${handoffHtml}</div>
        </div>

        <div class="mig-kpi-grid">${renderKpiTiles(summarizeUniversalReportKpis(r))}</div>

        ${notes.length ? `
          <div class="mig-warn-box is-calm" id="umig-done-notes">
            <div class="mig-warn-head"><svg class="icon" aria-hidden="true"><use href="#i-info-fill"/></svg><span>Follow-up notes</span></div>
            <ul class="mig-bullet-list">${notes.map((note) => `<li>${esc(note)}</li>`).join('')}</ul>
          </div>` : ''}

        ${hasErrors ? `
          <div class="mig-warn-box">
            <div class="mig-warn-head"><svg class="icon" aria-hidden="true"><use href="#i-warning"/></svg><span>Skipped items</span></div>
            <ul class="mig-bullet-list">${(r.itemErrors || []).map((e) => `<li><strong>${esc(e.itemLabel)}</strong> (${esc(e.phase)}): ${esc(e.errorMessage)}</li>`).join('')}</ul>
          </div>` : ''}`;
    }

    function applyHandoffState(view, options = {}) {
      hState.handoffView = view;
      if (options.activeMode) hState.handoffActiveMode = true;
      if (options.ready) hState.handoffReady = true;
      if (options.playerHref) hState.handoffPlayerHref = options.playerHref;
      if (options.readySummary) hState.handoffReadySummary = options.readySummary;

      const slot = doc.getElementById('umig-done-handoff');
      if (slot) {
        slot.hidden = false;
        slot.innerHTML = renderHandoffMarkup(view);
        const badgesEl = doc.getElementById('umig-done-badges');
        if (badgesEl && hState.report && hState.handoffActiveMode) {
          badgesEl.innerHTML = buildUniversalDoneBadgesHtml(hState.report, true);
        }
        const ctaEl = doc.getElementById('umig-done-cta-row');
        if (options.ready) {
          const headlineEl = doc.getElementById('umig-done-headline');
          if (headlineEl) headlineEl.textContent = 'Octo is live';
          const summaryEl = doc.getElementById('umig-done-summary');
          if (summaryEl && hState.handoffReadySummary) summaryEl.textContent = hState.handoffReadySummary;
          if (ctaEl && hState.report) {
            ctaEl.hidden = false;
            ctaEl.innerHTML = buildUniversalDoneCtaHtml(hState.report, false, hState.handoffPlayerHref);
          }
        } else if (ctaEl) {
          ctaEl.hidden = true;
        }
        return;
      }
      renderStep4();
    }

    async function loadSourcesAndProgress() {
      try {
        const [srcRes, progRes] = await Promise.all([
          api('/api/admin/migration/sources'),
          api('/api/admin/migration/progress'),
        ]);
        if (srcRes?.ok) {
          const data = await srcRes.json();
          if (Array.isArray(data.sources) && data.sources.length) hState.sources = data.sources;
          hState.detectedPaths = data.detectedPaths || [];
          const before = hState.users;
          hState.users = data.users || [];
          if (!hState.targetUser && hState.users.length) {
            hState.targetUser = hState.users[0];
          }
          hState.ownServerMode = Boolean(data.ownServerMode);
          hState.librarySongCount = Number(data.librarySongCount || 0);
          hState.tricklePerHour = Number(data.tricklePerHour || 12);
          renderSourcePicker();
          offerNewAccounts(before);
        }
        if (progRes?.ok) {
          const pdata = await progRes.json();
          renderHybridStrip(pdata.hybrid);
          placeUnmatched(doc, hybridStripEl, pdata.unmatched);
        }
      } catch (_) {
        // Fallback DEFAULT_SOURCES already rendered.
      }
    }

    async function runUniversalTestConnection() {
      const s = hState.selectedSource;
      if (!s) return;
      const out = doc.getElementById('umig-probe-result');
      if (out) { out.hidden = false; out.className = 'mig-probe-pill'; out.textContent = 'Checking connection…'; }
      try {
        const res = await api('/api/admin/migration/test-connection', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            sourceKind: s.kind,
            dbPath: doc.getElementById('umig-db-path')?.value || '',
            serverUrl: doc.getElementById('umig-server-url')?.value || '',
            apiToken: doc.getElementById('umig-api-token')?.value || '',
            username: doc.getElementById('umig-username')?.value || '',
            password: doc.getElementById('umig-password')?.value || '',
          }),
        });
        if (!res.ok) {
          const msg = await readErrorMessage(res, 'Connection test failed.');
          if (out) { out.className = 'mig-probe-pill err'; out.textContent = msg; }
          return;
        }
        const data = await res.json();
        if (out) {
          out.className = `mig-probe-pill ${data.ok ? 'ok' : 'err'}`;
          out.textContent = data.summary || (data.ok ? 'Connected.' : 'Connection failed.');
        }
      } catch (err) {
        if (out) { out.className = 'mig-probe-pill err'; out.textContent = err?.message || 'Connection test failed.'; }
      }
    }

    async function runUniversalInspect() {
      const s = hState.selectedSource;
      if (!s) return null;
      setHubError('');
      const fromStep3 = hState.step === 3;
      const statusEl = doc.getElementById('umig-step2-status');
      const step3StatusEl = fromStep3 ? doc.getElementById('umig-step3-status') : null;
      const prevStep3Status = step3StatusEl ? step3StatusEl.textContent : '';
      const btn = doc.getElementById('umig-scan-btn');
      const walReinspectBtn = doc.getElementById('umig-wal-reinspect-btn');
      const filesRecheckBtn = doc.getElementById('umig-files-recheck-btn');
      const filesRemapBtn = doc.getElementById('umig-files-apply-remap-btn');
      const runBtn = doc.getElementById('umig-run-btn');
      if (btn) btn.disabled = true;
      if (walReinspectBtn) walReinspectBtn.disabled = true;
      if (filesRecheckBtn) filesRecheckBtn.disabled = true;
      if (filesRemapBtn) filesRemapBtn.disabled = true;
      if (runBtn) runBtn.disabled = true;
      if (statusEl) statusEl.textContent = `Scanning ${s.name} and matching against your library…`;
      if (step3StatusEl) step3StatusEl.textContent = `Re-inspecting ${s.name}…`;
      try {
        const targetUsername =
          (fromStep3 ? doc.getElementById('umig-target-user')?.value : null)
          || doc.getElementById('umig-step2-target-user')?.value
          || hState.targetUser
          || null;
        if (targetUsername) hState.targetUser = targetUsername;
        const payload = {
          sourceKind: s.kind,
          dbPath: doc.getElementById('umig-db-path')?.value?.trim() || null,
          serverUrl: doc.getElementById('umig-server-url')?.value?.trim() || null,
          apiToken: doc.getElementById('umig-api-token')?.value?.trim() || null,
          username: doc.getElementById('umig-username')?.value?.trim() || null,
          password: doc.getElementById('umig-password')?.value || null,
          playlistUrl: doc.getElementById('umig-playlist-url')?.value?.trim() || null,
          targetUsername,
          treatHighRatingsAsLoved: Boolean(doc.getElementById('umig-plex-love')?.checked),
          files: hState.uploadedFiles.map((f) => ({ name: f.name, contentBase64: f.contentBase64 })),
        };
        if (hState.pathPrefixFrom) {
          payload.pathPrefixFrom = hState.pathPrefixFrom;
          payload.pathPrefixTo = hState.pathPrefixTo || '';
        }
        const res = await api('/api/admin/migration/universal/inspect', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(payload),
        });
        if (!res.ok) {
          setHubError(await readErrorMessage(res, `Could not inspect ${s.name}.`));
          return null;
        }
        hState.preview = await res.json();
        renderStep3();
        setHubStep(3);
        return hState.preview;
      } catch (err) {
        setHubError(err?.message || 'Could not reach Octo.');
        return null;
      } finally {
        if (btn) btn.disabled = false;
        if (walReinspectBtn) walReinspectBtn.disabled = false;
        if (filesRecheckBtn) filesRecheckBtn.disabled = false;
        if (filesRemapBtn) filesRemapBtn.disabled = false;
        if (runBtn) runBtn.disabled = false;
        if (statusEl) statusEl.textContent = '';
        if (step3StatusEl) step3StatusEl.textContent = prevStep3Status;
      }
    }

    async function runUniversalCommit() {
      if (!hState.preview) return null;
      const people = peopleToPlace()
        .map(({ name }) => ({ sourceUsername: name, targetUsername: hState.peopleChoices?.[name] || '' }))
        .filter((person) => person.targetUsername);
      if (peopleToPlace().length && !people.length) {
        showPeopleNote();
        const first = step3El.querySelector('[data-umig-person]');
        first?.scrollIntoView?.({ block: 'center' });
        first?.focus?.();
        return null;
      }
      cancelHandoff();
      setHubError('');
      const btn = doc.getElementById('umig-run-btn');
      const statusEl = doc.getElementById('umig-step3-status');
      const progressEl = doc.getElementById('umig-run-progress');
      if (btn) btn.disabled = true;
      if (statusEl) statusEl.textContent = 'Saving safety snapshot and importing into Octo…';
      let progress = null;
      try {
        const plBoxes = Array.from(step3El.querySelectorAll('[data-umig-pl]'));
        const selectedPlaylistIds = plBoxes.length
          ? plBoxes.filter((cb) => cb.checked && !cb.closest?.('[data-umig-pl-owner]')?.hidden).map((cb) => cb.dataset.umigPl)
          : null;
        const trackOverrides = {};
        for (const sel of Array.from(step3El.querySelectorAll('[data-umig-override]'))) {
          const songId = (sel.value || '').trim();
          if (songId) trackOverrides[Number(sel.dataset.umigOverride)] = songId;
        }
        const keepBest = doc.getElementById('umig-keep-best')?.checked !== false;
        const acquireEl = doc.getElementById('umig-acquire-toggle');
        const hybridEl = doc.getElementById('umig-hybrid-toggle');
        const switchEl = doc.getElementById('umig-switch-octo');
        const payload = {
          sessionId: hState.preview.sessionId,
          targetUsername: doc.getElementById('umig-target-user')?.value || people[0]?.targetUsername || null,
          sourceUsername: null,
          people,
          selectedPlaylistIds,
          mergePlaylists: doc.getElementById('umig-merge-pl')?.checked !== false,
          keepHighestPlayCount: keepBest,
          keepExistingRatings: keepBest,
          hybridStreamUnmatched: hybridEl ? hybridEl.checked : hState.hybridStream,
          acquireMissing: acquireEl ? acquireEl.checked : hState.acquireMissing,
          trackOverrides,
          switchToOctoMode: Boolean(switchEl?.checked),
        };
        progress = beginLiveMigrationProgress(progressEl, Boolean(payload.switchToOctoMode));
        const res = await api('/api/admin/migration/universal/run', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(payload),
        });
        if (!res.ok) {
          progress.hide();
          setHubError(await readErrorMessage(res, 'Migration could not complete.'));
          return null;
        }
        hState.report = await res.json();
        hState.handoffView = null;
        hState.handoffActiveMode = false;
        hState.handoffReady = false;
        hState.handoffReadySummary = '';
        await progress.finish(hState.report, true);
        progress.hide();
        renderStep4();
        setHubStep(4);
        if (hState.report.status === 'completed_with_errors') {
          toast(`Imported from ${hState.selectedSource?.name || 'source'} with some skipped items.`, {
            source: hState.selectedSource?.kind,
            iconSymbol: hState.selectedSource?.iconId,
          });
        } else {
          toast(`Imported from ${hState.selectedSource?.name || 'source'}.`, {
            source: hState.selectedSource?.kind,
            iconSymbol: hState.selectedSource?.iconId,
          });
        }
        loadSourcesAndProgress();
        if (hState.report.switchedToOctoMode) onModeSwitched('Octo');
        return hState.report;
      } catch (err) {
        progress?.hide();
        setHubError(err?.message || 'Could not reach Octo.');
        return null;
      } finally {
        if (btn) btn.disabled = false;
        if (statusEl) statusEl.textContent = '';
      }
    }

    hubEl.addEventListener('click', (ev) => {
      const secretToggle = ev.target.closest('.mig-secret-toggle[data-target]');
      if (secretToggle) {
        const target = doc.getElementById(secretToggle.getAttribute('data-target'));
        if (target) {
          const showing = target.type === 'text';
          target.type = showing ? 'password' : 'text';
          secretToggle.textContent = showing ? 'Show' : 'Hide';
          secretToggle.setAttribute('aria-pressed', String(!showing));
        }
        return;
      }
      const pick = ev.target.closest('[data-pick-source]');
      if (pick) {
        const src = hState.sources.find((s) => s.kind === pick.dataset.pickSource);
        if (src) openSourceStep2(src);
        return;
      }
      const modeBtn = ev.target.closest('[data-umig-mode]');
      if (modeBtn) {
        hState.inputMode = modeBtn.dataset.umigMode;
        hState.pathPrefixFrom = '';
        hState.pathPrefixTo = '';
        hState.lastMusicFilesStatus = null;
        renderStep2();
        return;
      }
      const fillDb = ev.target.closest('[data-fill-db]');
      if (fillDb) {
        hState.pathPrefixFrom = '';
        hState.pathPrefixTo = '';
        hState.lastMusicFilesStatus = null;
        const inp = doc.getElementById('umig-db-path');
        if (inp) inp.value = fillDb.dataset.fillDb;
        return;
      }
      const rmFile = ev.target.closest('[data-rm-file]');
      if (rmFile) {
        hState.uploadedFiles.splice(Number(rmFile.dataset.rmFile), 1);
        hState.pathPrefixFrom = '';
        hState.pathPrefixTo = '';
        hState.lastMusicFilesStatus = null;
        renderFileChips();
        return;
      }
      const onboardBtn = ev.target.closest('[data-onboard-choice]');
      if (onboardBtn) {
        hState.acquireMissing = onboardBtn.dataset.onboardChoice === 'hybrid-acquire';
        hState.hybridStream = true;
        step3El.querySelectorAll('[data-onboard-choice]').forEach((b) => {
          b.classList.toggle('is-selected', b === onboardBtn);
        });
        return;
      }
      if (ev.target.closest('#umig-back-1') || ev.target.closest('#umig-cancel-2') || ev.target.closest('#umig-import-another')) {
        returnToSourcePicker();
        return;
      }
      if (ev.target.closest('#umig-change-input') || ev.target.closest('#umig-back-2')) {
        setHubError('');
        hState.preview = null;
        hState.hadWalWarning = false;
        hState.pathPrefixFrom = '';
        hState.pathPrefixTo = '';
        hState.lastMusicFilesStatus = null;
        setHubStep(2);
        return;
      }
      if (ev.target.closest('#umig-wal-reinspect-btn')) {
        runUniversalInspect();
        return;
      }
      if (ev.target.closest('#umig-files-recheck-btn')) {
        runUniversalInspect();
        return;
      }
      const applyRemapBtn = ev.target.closest('#umig-files-apply-remap-btn');
      if (applyRemapBtn) {
        hState.pathPrefixFrom = applyRemapBtn.getAttribute?.('data-prefix-from') ?? applyRemapBtn.dataset?.prefixFrom ?? '';
        hState.pathPrefixTo = applyRemapBtn.getAttribute?.('data-prefix-to') ?? applyRemapBtn.dataset?.prefixTo ?? '';
        runUniversalInspect();
        return;
      }
      const csvBtn = ev.target.closest('[data-umig-csv-job]');
      if (csvBtn) {
        downloadUnmatchedCsv(csvBtn.dataset.umigCsvJob, csvBtn);
        return;
      }
      if (ev.target.closest('#umig-test-conn')) {
        runUniversalTestConnection();
        return;
      }
      if (ev.target.closest('#umig-scan-btn')) {
        runUniversalInspect();
        return;
      }
      if (ev.target.closest('#umig-run-btn')) {
        runUniversalCommit();
        return;
      }
      if (ev.target.closest('#umig-restart-now-btn')) {
        if (onSwitchRequested) onSwitchRequested({ flow: 'universal' });
        else startRestartHandoff('universal');
        return;
      }
      if (ev.target.closest('#umig-handoff-retry-btn')) {
        startRestartHandoff('universal', { skipRestartPost: true });
      }
    });

    async function downloadUnmatchedCsv(jobId, btn) {
      if (!jobId) return;
      if (btn) btn.disabled = true;
      try {
        const res = await api(`/api/admin/migration/jobs/${encodeURIComponent(jobId)}/unmatched.csv`);
        if (!res.ok) {
          toast(await readErrorMessage(res, 'Unmatched CSV expired or was not found.'));
          return;
        }
        const csvText = await res.text();
        if (typeof Blob !== 'undefined' && typeof URL !== 'undefined' && URL.createObjectURL) {
          const blob = new Blob([csvText], { type: 'text/csv;charset=utf-8' });
          const url = URL.createObjectURL(blob);
          const a = doc.createElement('a');
          a.href = url;
          a.download = 'octo-unmatched-tracks.csv';
          doc.body?.appendChild(a);
          a.click();
          a.remove();
          URL.revokeObjectURL(url);
        }
      } catch (err) {
        toast(err?.message || 'Could not download unmatched.csv.');
      } finally {
        if (btn) btn.disabled = false;
      }
    }

    function updateMatchReviewCounts() {
      const p = hState.preview;
      if (!p || !step3El) return;
      if (hState.selectedSource?.isServer && Number(p.librarySongCount) === 0 && p.musicFiles?.status === 'verified') {
        return;
      }
      const ms = p.matchSummary || {};
      const resolvedOverrides = Array.from(step3El.querySelectorAll('[data-umig-override]'))
        .filter((sel) => (sel.value || '').trim().length > 0).length;
      const baseNotOwned = Number(ms.unmatched || 0) + Number(ms.ambiguous || 0);
      const remaining = Math.max(0, baseNotOwned - resolvedOverrides);
      const matched = Number(ms.matchedTotal || 0) + resolvedOverrides;
      const estHours = Math.max(1, Math.ceil(remaining / Math.max(1, p.tricklePerHour || 12)));

      const matchedBadge = doc.getElementById('umig-matched-badge');
      if (matchedBadge) {
        matchedBadge.classList?.toggle?.('ok', matched > 0);
        matchedBadge.textContent = p.onboardingMode === 'streaming_zero_local' && matched === 0
          ? `Zero-Wait ready · ${fmtNum(ms.total)} tracks`
          : `Matched ${fmtNum(matched)} / ${fmtNum(ms.total)} in ${fmtNum(ms.elapsedMs)} ms`;
      }
      const notOwnedBadge = doc.getElementById('umig-not-owned-badge');
      if (notOwnedBadge) {
        notOwnedBadge.hidden = remaining === 0;
        notOwnedBadge.textContent = `${fmtNum(remaining)} streaming / missing`;
      }
      const acquireTitle = doc.getElementById('umig-acquire-title');
      if (acquireTitle) {
        acquireTitle.textContent = `Curate & acquire the missing diff (${fmtNum(remaining)} tracks)`;
      }
      const reassureText = doc.getElementById('umig-reassure-text');
      if (reassureText) {
        reassureText.textContent = remaining === 0
          ? `All ${fmtNum(matched)} tracks now bind straight to your owned files.`
          : `All ${fmtNum(matched)} local songs bind straight to your owned files. The remaining ${fmtNum(remaining)} tracks stay playable via YouTube so your playlists have zero empty holes.`;
      }
      const onboardDesc = doc.getElementById('umig-onboard-acquire-desc');
      if (onboardDesc) {
        onboardDesc.textContent = `Play everything today via YouTube while Octo gently acquires all ${fmtNum(remaining)} tracks (~${estHours}h at ${p.tricklePerHour}/hr) and upgrades each entry to local FLAC in place.`;
      }
    }

    hubEl.addEventListener('change', (ev) => {
      if (ev.target?.id === 'umig-file-input') {
        addBrowserFiles(ev.target.files);
        ev.target.value = '';
        return;
      }
      if (ev.target?.id === 'umig-step2-target-user' || ev.target?.id === 'umig-target-user') {
        hState.targetUser = ev.target.value || '';
        return;
      }
      if (ev.target?.dataset?.umigPerson !== undefined) {
        choosePerson(ev.target.dataset.umigPerson, ev.target.value || '');
        return;
      }
      if (ev.target?.matches?.('[data-umig-override]') || ev.target?.dataset?.umigOverride !== undefined) {
        updateMatchReviewCounts();
      }
    });

    hubEl.addEventListener('dragover', (ev) => {
      const dz = ev.target.closest?.('#umig-dropzone');
      if (dz) {
        ev.preventDefault();
        dz.classList.add('is-dragover');
      }
    });
    hubEl.addEventListener('dragleave', (ev) => {
      const dz = ev.target.closest?.('#umig-dropzone');
      if (dz) dz.classList.remove('is-dragover');
    });
    hubEl.addEventListener('drop', (ev) => {
      const dz = ev.target.closest?.('#umig-dropzone');
      if (dz) {
        ev.preventDefault();
        dz.classList.remove('is-dragover');
        addBrowserFiles(ev.dataTransfer?.files);
      }
    });

    function returnToSourcePicker() {
      cancelHandoff();
      cancelProgress();
      setHubError('');
      hState.preview = null;
      hState.report = null;
      hState.uploadedFiles = [];
      hState.selectedSource = null;
      hState.hadWalWarning = false;
      hState.pathPrefixFrom = '';
      hState.pathPrefixTo = '';
      hState.lastMusicFilesStatus = null;
      hState.handoffView = null;
      hState.handoffActiveMode = false;
      hState.handoffReady = false;
      hState.handoffReadySummary = '';
      if (navCardEl) navCardEl.hidden = true;
      hubEl.hidden = false;
      setHubStep(1);
    }

    backToHubBtn?.addEventListener('click', () => {
      returnToSourcePicker();
    });

    reconcileBtn?.addEventListener('click', async () => {
      reconcileBtn.disabled = true;
      try {
        const res = await api('/api/admin/migration/reconcile', { method: 'POST' });
        if (!res.ok) {
          toast(await readErrorMessage(res, 'Could not check library for upgraded files.'));
          return;
        }
        const data = await res.json();
        renderHybridStrip(data.hybrid);
        const upgraded = Number(data.upgraded || 0);
        const aliasesBound = Number(data.aliasesBound || 0);
        let msg = 'Checked library: all landed files are already up to date.';
        if (upgraded > 0 && aliasesBound > 0) {
          msg = `Upgraded ${fmtNum(upgraded)} streaming ${upgraded === 1 ? 'track' : 'tracks'} to owned local files and bound ${fmtNum(aliasesBound)} migrated library ${aliasesBound === 1 ? 'item' : 'items'}.`;
        } else if (upgraded > 0) {
          msg = `Upgraded ${fmtNum(upgraded)} streaming ${upgraded === 1 ? 'track' : 'tracks'} to owned local files.`;
        } else if (aliasesBound > 0) {
          msg = `Bound ${fmtNum(aliasesBound)} migrated library ${aliasesBound === 1 ? 'item' : 'items'} to local files.`;
        }
        toast(msg, { source: 'octo' });
      } catch (err) {
        toast(err?.message || 'Could not reach Octo to check library.');
      } finally {
        reconcileBtn.disabled = false;
      }
    });

    renderSourcePicker();
    setHubStep(1);
    loadSourcesAndProgress();

    return {
      getHubState: () => ({ ...hState }),
      openSourceStep2,
      returnToSourcePicker,
      runUniversalInspect,
      runUniversalCommit,
      updateMatchReviewCounts,
      refresh: loadSourcesAndProgress,
      setHubStep,
      applyHandoffState,
      startRestartHandoff: () => startRestartHandoff('universal'),
      markSwitched: (summary) => {
        if (!hState.report?.switchedToOctoMode) return;
        hState.handoffView = null;
        hState.handoffActiveMode = true;
        hState.handoffReady = true;
        hState.handoffReadySummary = summary;
        renderStep4();
      },
    };
  }

  root.OctoMigration = {
    DEFAULT_SOURCES,
    buildPayload,
    classifyMigrationWarnings,
    findPasswordGaps,
    groupPasswordOutcomes,
    renderPasswordOutcomesMarkup,
    readScanProgress,
    renderMusicFilesPreflightMarkup,
    renderPauseServerHelpMarkup,
    renderPeoplePickerMarkup,
    defaultPeopleChoices,
    peopleChoiceNote,
    needsMoreAccounts,
    alsoCameAcross,
    renderUnmatchedMarkup,
    reportFollowUps,
    summarizePreviewKpis,
    summarizeReportKpis,
    summarizeUniversalPreviewKpis,
    summarizeUniversalReportKpis,
    mount,
  };
})(typeof window !== 'undefined' ? window : globalThis);
