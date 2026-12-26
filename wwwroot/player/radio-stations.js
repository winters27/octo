// Radio stations (#/radio-stations): the internet radio stations everyone on this server can
// tune in to, where an admin adds, edits and deletes them (Navidrome lets only admins change
// stations, and Octo does the same). Through Subsonic createInternetRadioStation,
// updateInternetRadioStation and deleteInternetRadioStation, so it works with Octo's own library
// and with Navidrome. Opened from Live radio.
(function (root) {
  'use strict';

  const WORDS = Object.freeze({
    title: 'Radio stations',
    sub: 'Internet radio everyone on this server can tune in to from Live radio.',
    adminsOnlyTitle: 'Only admins change stations',
    adminsOnlyBody: 'Ask the person who runs this server to add the station you want. You can listen to every station in Live radio.',
    emptyTitle: 'No stations yet',
    emptyBody: 'Add a station with the web address of its stream, and everyone on this server can tune in from Live radio.',
    madeByOcto: 'Made by Octo from what you play',
    nameMissing: 'Give the station a name.',
    streamMissing: 'Paste the full stream address, starting with http or https.',
    homeBad: 'Use a full web address starting with http or https, or leave it empty.',
    added: name => `Added ${name}.`,
    saved: name => `Saved ${name}.`,
    deleted: name => `Deleted ${name}.`,
  });

  function pagesKit() {
    return root.OctoPlayerPages;
  }

  // The form's problems, one line per field, or null when it can be sent
  function checkStation({ name = '', streamUrl = '', homepageUrl = '' } = {}) {
    const kit = pagesKit();
    const problems = {};
    if (!String(name).trim()) problems.name = WORDS.nameMissing;
    if (!kit.webAddress(streamUrl)) problems.streamUrl = WORDS.streamMissing;
    if (String(homepageUrl).trim() && !kit.webAddress(homepageUrl)) problems.homepageUrl = WORDS.homeBad;
    return Object.keys(problems).length ? problems : null;
  }

  // What create or updateInternetRadioStation gets: Subsonic's own spelling, homepageUrl
  function stationParams({ name = '', streamUrl = '', homepageUrl = '' } = {}, id = '') {
    const params = {
      name: String(name).trim(),
      streamUrl: String(streamUrl).trim(),
      homepageUrl: String(homepageUrl).trim(),
    };
    if (id) params.id = String(id);
    return params;
  }

  function isAdmin(profile) {
    return profile?.adminRole === true;
  }

  // True for Octo's own stations (Starter Radio, Your Radio): they stream from its /radio/stream/
  // route and are made from what people play, so they are listed but never edited or deleted
  function isMadeByOcto(station) {
    return /\/radio\/stream\/[^/]+$/.test(String(station?.streamUrl || ''));
  }

  function fieldHtml(esc, { key, label, value = '', type = 'text', hint = '', autocomplete = 'off', inputmode = '' }) {
    return `
      <label class="field">
        <span>${esc(label)}</span>
        <input type="${type}" name="${key}" value="${esc(value)}" autocomplete="${autocomplete}" spellcheck="false"${inputmode ? ` inputmode="${inputmode}"` : ''} aria-describedby="rs-${key}-note" />
        <span class="pp-hint${hint ? '' : ' is-empty'}" id="rs-${key}-note" data-rs-note="${key}" data-hint="${esc(hint)}">${esc(hint)}</span>
      </label>`;
  }

  function formHtml(esc, station) {
    const s = station || {};
    return `
      <form class="pp-form" data-rs-form novalidate>
        ${fieldHtml(esc, { key: 'name', label: 'Name', value: s.name || '' })}
        ${fieldHtml(esc, { key: 'streamUrl', label: 'Stream address', value: s.streamUrl || '', type: 'url', inputmode: 'url', hint: 'The address your radio app or the station\'s site plays from.' })}
        ${fieldHtml(esc, { key: 'homepageUrl', label: 'Home page', value: s.homePageUrl || s.homepageUrl || '', type: 'url', inputmode: 'url', hint: 'Optional. Shown under the station name.' })}
        <div class="pp-alert" data-rs-alert role="alert" hidden></div>
        <div class="pp-form-foot">
          <button type="button" class="btn btn-ghost" data-close-modal="1">Cancel</button>
          <button type="submit" class="btn btn-primary" data-rs-save>${station ? 'Save' : 'Add station'}</button>
        </div>
      </form>`;
  }

  const LOOKS = Object.freeze({
    idle: { label: 'Listen', says: 'Listen to', icon: 'pi-play', press: 'play' },
    connecting: { label: 'Connecting', says: 'Stop connecting to', icon: '', press: 'toggle' },
    playing: { label: 'Pause', says: 'Pause', icon: 'pi-pause', press: 'toggle', chip: 'Playing now' },
    paused: { label: 'Listen', says: 'Listen to', icon: 'pi-play', press: 'toggle', chip: 'Paused' },
    failed: { label: 'Try again', says: 'Try again to listen to', icon: 'pi-play', press: 'play', chip: "Couldn't connect" },
  });

  function stateOf(live, station) {
    if (!live?.url || live.url !== station?.streamUrl) return 'idle';
    if (live.failed) return 'failed';
    if (live.loading) return 'connecting';
    return live.playing ? 'playing' : 'paused';
  }

  function chipHtml(esc, state) {
    const { chip } = LOOKS[state];
    return chip ? `<span class="pp-chip${state === 'failed' ? ' is-warn' : ''}">${esc(chip)}</span>` : '';
  }

  function listenHtml(esc, station, state, attrs, cls = '') {
    const look = LOOKS[state];
    const mark = look.icon
      ? `<svg class="ic" aria-hidden="true"><use href="#${look.icon}"/></svg>`
      : '<span class="rs-spin" aria-hidden="true"></span>';
    return `<button type="button" class="btn btn-sm rs-listen${cls}" ${attrs} aria-label="${esc(`${look.says} ${station.name || 'this station'}`)}">${mark}<span>${look.label}</span></button>`;
  }

  function sourceWords(station) {
    return isMadeByOcto(station)
      ? WORDS.madeByOcto
      : pagesKit().hostOf(station?.homePageUrl || station?.homepageUrl || station?.streamUrl);
  }

  function rowHtml(ctx, station, live) {
    const { esc } = ctx;
    const kit = pagesKit();
    const id = String(station.id || '');
    const state = stateOf(live, station);
    const made = isMadeByOcto(station);
    const rawHome = station.homePageUrl || station.homepageUrl || '';
    const home = kit.webAddress(rawHome) ? String(rawHome).trim() : '';
    const name = station.name || 'this station';
    const where = made
      ? `<span>${esc(WORDS.madeByOcto)}</span>`
      : `<span>${esc(kit.hostOf(station.streamUrl))}</span>${home ? `<a class="rs-home" href="${esc(home)}" target="_blank" rel="noopener noreferrer">${esc(kit.hostOf(home))}</a>` : ''}`;
    const tools = made
      ? '<span class="rs-tools-gap" aria-hidden="true"></span>'
      : `<button type="button" class="icon-btn" data-rs-edit="${esc(id)}" aria-label="Edit ${esc(name)}" title="Edit">
            <svg class="ic" aria-hidden="true"><use href="#pi-pencil"/></svg>
          </button>
          <button type="button" class="icon-btn is-danger" data-rs-delete="${esc(id)}" aria-label="Delete ${esc(name)}" title="Delete">
            <svg class="ic" aria-hidden="true"><use href="#pi-trash"/></svg>
          </button>`;
    return `
      <li class="pp-row rs-row${state === 'idle' ? '' : ' is-live'}${made ? ' is-made' : ''}" data-rs-row="${esc(id)}" data-rs-state="${state}">
        <span class="pp-art rs-art" aria-hidden="true"></span>
        <div class="pp-text">
          <div class="pp-title">${esc(station.name || 'Unnamed station')} ${chipHtml(esc, state)}</div>
          <div class="pp-meta">${where}</div>
        </div>
        <div class="pp-actions">
          ${listenHtml(esc, station, state, `data-rs-listen="${esc(id)}"`)}
          ${tools}
        </div>
      </li>`;
  }

  function headHtml(esc, { admin, count }) {
    return `
      <button type="button" class="back-btn" data-go-back="explore"><svg class="ic"><use href="#pi-back"/></svg>Back</button>
      <header class="page-head pp-head">
        <h1>${esc(WORDS.title)}</h1>
        <p class="pp-sub">${esc(WORDS.sub)}</p>
        ${admin && count ? `<div class="page-controls">
          <button type="button" class="btn btn-primary" data-rs-add><svg class="ic" aria-hidden="true"><use href="#pi-plus"/></svg>Add station</button>
          <span class="spacer"></span>
          <span class="page-count">${esc(pagesKit().plural(count, 'station', 'stations'))}</span>
        </div>` : ''}
      </header>`;
  }

  function showProblems(form, problems) {
    form.querySelectorAll('[data-rs-note]').forEach(note => {
      const key = note.dataset.rsNote;
      const words = problems?.[key] || '';
      note.textContent = words || note.dataset.hint || '';
      note.classList.toggle('is-error', Boolean(words));
      note.classList.toggle('is-empty', !words && !note.dataset.hint);
      form.querySelector(`input[name="${key}"]`)?.setAttribute('aria-invalid', words ? 'true' : 'false');
    });
  }

  function render(ctx) {
    const kit = pagesKit();
    const stage = ctx.stage();
    if (!stage) return undefined;
    const state = { stations: [], admin: false };

    function draw() {
      const { esc } = ctx;
      const live = ctx.liveRadio();
      let body;
      if (!state.admin) {
        body = ctx.stateCard(WORDS.adminsOnlyTitle, WORDS.adminsOnlyBody, {
          icon: 'pi-radio',
          action: '<a class="btn btn-primary" href="#/explore">Go to Live radio</a>',
        });
      } else if (!state.stations.length) {
        body = ctx.stateCard(WORDS.emptyTitle, WORDS.emptyBody, {
          icon: 'pi-radio',
          action: '<button type="button" class="btn btn-primary" data-rs-add>Add station</button>',
        });
      } else {
        body = `<ul class="pp-list" aria-label="Radio stations">${state.stations.map(st => rowHtml(ctx, st, live)).join('')}</ul>`;
      }
      stage.innerHTML = `<div class="pp-page rs-page">${headHtml(esc, { admin: state.admin, count: state.stations.length })}${body}</div>`;
    }

    function follow() {
      if (!ctx.live()) return;
      const live = ctx.liveRadio();
      stage.querySelectorAll('[data-rs-row]').forEach(row => {
        const station = find(row.dataset.rsRow);
        if (!station || row.dataset.rsState === stateOf(live, station)) return;
        const focused = row.querySelector('[data-rs-listen]') === row.ownerDocument?.activeElement;
        row.outerHTML = rowHtml(ctx, station, live);
        if (focused) stage.querySelector(`[data-rs-listen="${root.CSS.escape(String(station.id))}"]`)?.focus();
      });
    }
    root.addEventListener?.('octo-radio-change', follow, ctx.signal ? { signal: ctx.signal } : undefined);

    function find(id) {
      return state.stations.find(st => String(st.id) === String(id)) || null;
    }

    function openForm(station, trigger) {
      ctx.openModal(station ? 'Edit station' : 'Add a station', formHtml(ctx.esc, station), body => {
        const form = body.querySelector('[data-rs-form]');
        const save = body.querySelector('[data-rs-save]');
        const alert = body.querySelector('[data-rs-alert]');
        const value = name => form.querySelector(`input[name="${name}"]`)?.value || '';
        form?.querySelector('input[name="name"]')?.focus();
        form?.addEventListener('input', ev => {
          const note = form.querySelector(`[data-rs-note="${ev.target?.name}"]`);
          if (note?.classList.contains('is-error')) {
            note.textContent = note.dataset.hint || '';
            note.classList.remove('is-error');
            note.classList.toggle('is-empty', !note.dataset.hint);
            ev.target.setAttribute('aria-invalid', 'false');
          }
          if (alert) alert.hidden = true;
        });
        form?.addEventListener('submit', async ev => {
          ev.preventDefault();
          const values = { name: value('name'), streamUrl: value('streamUrl'), homepageUrl: value('homepageUrl') };
          const problems = checkStation(values);
          showProblems(form, problems || {});
          if (problems) {
            form.querySelector(`input[name="${Object.keys(problems)[0]}"]`)?.focus();
            return;
          }
          const params = stationParams(values, station?.id);
          const label = save?.textContent || '';
          if (save) { save.disabled = true; save.textContent = 'Saving…'; }
          try {
            await ctx.client.call(station ? 'updateInternetRadioStation' : 'createInternetRadioStation', params);
            ctx.closeModal();
            ctx.toast(station ? WORDS.saved(params.name) : WORDS.added(params.name));
            await load();
          } catch (err) {
            if (save) { save.disabled = false; save.textContent = label; }
            if (alert) {
              alert.textContent = kit.errorWords(err) || kit.WORDS.noAnswer;
              alert.hidden = false;
            }
          }
        });
      }, { returnFocusTo: trigger });
    }

    function openDelete(station, trigger) {
      const name = station.name || 'this station';
      ctx.openModal('Delete this station?', `
        <p class="pp-note pp-note-lead"><strong>${ctx.esc(name)}</strong> leaves Live radio for everyone on this server. This can't be undone.</p>
        <div class="pp-alert" data-rs-alert role="alert" hidden></div>
        <div class="pp-form-foot">
          <button type="button" class="btn btn-ghost" data-close-modal="1">Cancel</button>
          <button type="button" class="btn btn-danger" data-rs-confirm-delete>Delete station</button>
        </div>`, body => {
        const go = body.querySelector('[data-rs-confirm-delete]');
        go?.addEventListener('click', async () => {
          go.disabled = true;
          try {
            await ctx.client.call('deleteInternetRadioStation', { id: station.id });
            ctx.closeModal();
            ctx.toast(WORDS.deleted(name));
            await load();
          } catch (err) {
            go.disabled = false;
            const alert = body.querySelector('[data-rs-alert]');
            if (alert) {
              alert.textContent = kit.errorWords(err) || kit.WORDS.noAnswer;
              alert.hidden = false;
            }
          }
        });
      }, { returnFocusTo: trigger });
    }

    function onClick(ev) {
      if (!ctx.live()) {
        stage.removeEventListener('click', onClick);
        return;
      }
      const add = ev.target.closest('[data-rs-add]');
      if (add) {
        openForm(null, add);
        return;
      }
      const listen = ev.target.closest('[data-rs-listen]');
      if (listen) {
        const station = find(listen.dataset.rsListen);
        if (station && LOOKS[stateOf(ctx.liveRadio(), station)].press === 'toggle') ctx.toggleRadio();
        else if (station) ctx.playRadio(station);
        return;
      }
      const edit = ev.target.closest('[data-rs-edit]');
      if (edit) {
        const station = find(edit.dataset.rsEdit);
        if (station) openForm(station, edit);
        return;
      }
      const del = ev.target.closest('[data-rs-delete]');
      if (del) {
        const station = find(del.dataset.rsDelete);
        if (station) openDelete(station, del);
      }
    }
    stage.addEventListener('click', onClick, ctx.signal ? { signal: ctx.signal } : undefined);

    async function load() {
      try {
        const env = await ctx.client.call('getInternetRadioStations', {}, null, { signal: ctx.signal });
        if (!ctx.live()) return;
        const list = env?.internetRadioStations?.internetRadioStation;
        state.stations = Array.isArray(list) ? list : [];
        draw();
      } catch (err) {
        if (!ctx.live() || err?.aborted) return;
        stage.innerHTML = `<div class="pp-page rs-page">${headHtml(ctx.esc, { admin: false, count: 0 })}
          ${ctx.stateCard("Couldn't load the stations", kit.errorWords(err) || kit.WORDS.noAnswer, {
            icon: 'pi-signal',
            tone: 'error',
            action: '<button type="button" class="btn btn-primary" data-rs-retry>Try again</button>',
          })}</div>`;
        stage.querySelector('[data-rs-retry]')?.addEventListener('click', () => {
          ctx.setLoading('Loading stations…', 'spinner');
          load();
        });
      }
    }

    ctx.setLoading('Loading stations…', 'spinner');
    return (async () => {
      state.admin = isAdmin(await ctx.profile());
      if (!ctx.live()) return;
      if (!state.admin) {
        draw();
        ctx.animateStage();
        return;
      }
      await load();
      if (ctx.live()) ctx.animateStage();
    })();
  }

  root.OctoRadioStationsPage = { WORDS, LOOKS, stateOf, listenHtml, sourceWords, checkStation, stationParams, isAdmin, isMadeByOcto, render };
  pagesKit()?.define('radio-stations', { render, nav: 'explore' });
})(typeof window !== 'undefined' ? window : globalThis);
