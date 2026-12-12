// Shares (#/shares): the listening links this person made, with copy, open, edit (name, how long
// the link works, downloads) and delete. Admins also see everyone else's links, as in Navidrome.
// Everything goes through Subsonic getShares, updateShare and deleteShare, so it works the same
// with Octo's own library and with Navidrome; the downloads switch shows only when the server
// says whether a link allows them.
(function (root) {
  'use strict';

  const DAY_MS = 24 * 3600 * 1000;
  const EXPIRY_CHOICES = Object.freeze([
    ['1d', '1 day from now', DAY_MS],
    ['7d', '7 days from now', 7 * DAY_MS],
    ['30d', '30 days from now', 30 * DAY_MS],
  ]);

  const WORDS = Object.freeze({
    title: 'Shares',
    sub: 'Listening links you made. Anyone with a link can play it in a browser, no account needed.',
    subAll: 'Every listening link on this server, from everyone. Anyone with a link can play it in a browser.',
    emptyTitle: 'No share links yet',
    emptyBody: 'Share a song, album or playlist from its menu or from Now Playing, and the link shows up here.',
    noneOfYours: "You haven't made any links yet. Links other people made are under Everyone's.",
    sharingOff: 'Sharing is off on this server',
    sharingOffBody: 'The person who runs this server can turn sharing on.',
    sharingOffOwner: 'Navidrome decides this one. Set ND_ENABLESHARING to true where Navidrome runs, then restart it.',
    copyBlocked: "Your browser didn't let Octo copy it. Select the link and copy it.",
    copied: 'Link copied.',
    deleted: 'Share link deleted.',
    saved: 'Share link saved.',
  });

  function pagesKit() {
    return root.OctoPlayerPages;
  }

  function expiresMs(share) {
    const ms = Date.parse(String(share?.expires || ''));
    return Number.isFinite(ms) && ms > 0 ? ms : 0;
  }

  function isExpired(share, now = Date.now()) {
    const ms = expiresMs(share);
    return ms > 0 && ms <= now;
  }

  // "Expires Dec 18, 2026", "Expired Dec 1, 2026" or "Never expires"
  function expiryWords(share, now = Date.now()) {
    const ms = expiresMs(share);
    if (!ms) return 'Never expires';
    const date = pagesKit().formatDate(ms);
    return ms <= now ? `Expired ${date}` : `Expires ${date}`;
  }

  function visitWords(share) {
    const n = Math.max(0, Math.floor(Number(share?.visitCount) || 0));
    if (n === 0) return 'Not opened yet';
    if (n === 1) return 'Opened once';
    return `Opened ${n.toLocaleString('en-US')} times`;
  }

  // What is in the link: an album, one song, or a count of songs
  function contentsWords(share) {
    const entries = Array.isArray(share?.entry) ? share.entry : [];
    if (!entries.length) return 'Nothing in it anymore';
    const first = entries[0] || {};
    const by = first.artist ? ` by ${first.artist}` : '';
    if (entries.length === 1) return `${first.title || 'One song'}${by}`;
    const albumKey = e => String(e?.albumId || e?.album || '');
    if (first.album && entries.every(e => albumKey(e) === albumKey(first))) return `${first.album}${by}`;
    return pagesKit().plural(entries.length, 'song', 'songs');
  }

  function titleOf(share) {
    return String(share?.description || '').trim() || contentsWords(share);
  }

  function isMine(share, username) {
    return String(share?.username || '').toLowerCase() === String(username || '').toLowerCase();
  }

  // What updateShare gets from the edit form. An unchanged expiry is sent as it is (Navidrome
  // clears one that is left out), "never" as 0.
  function editParams(share, { description = '', expiry = 'keep', downloadable } = {}, now = Date.now()) {
    const params = { id: share.id, description: String(description).trim() };
    if (expiry === 'never') params.expires = 0;
    else if (expiry === 'keep') params.expires = expiresMs(share) || 0;
    else {
      const choice = EXPIRY_CHOICES.find(([key]) => key === expiry);
      params.expires = choice ? now + choice[2] : expiresMs(share) || 0;
    }
    if (typeof downloadable === 'boolean' && typeof share.downloadable === 'boolean') {
      params.downloadable = downloadable ? 'true' : 'false';
    }
    return params;
  }

  function rowHtml(ctx, share, { username, showOwner }) {
    const { esc } = ctx;
    const first = Array.isArray(share.entry) ? share.entry[0] : null;
    const art = first?.coverArt ? ctx.client.coverArtUrl(first.coverArt, 96) : '';
    const expired = isExpired(share);
    const meta = [];
    if (String(share.description || '').trim()) meta.push(contentsWords(share));
    meta.push(expired ? `Ended ${pagesKit().formatDate(expiresMs(share))}` : expiryWords(share));
    meta.push(visitWords(share));
    if (share.downloadable === true) meta.push('Downloads on');
    const owner = showOwner && !isMine(share, username) ? share.username : '';
    const title = titleOf(share);
    return `
      <li class="pp-row shares-row${expired ? ' is-expired' : ''}" data-share-row="${esc(share.id)}">
        <span class="pp-art" aria-hidden="true">
          <span class="art-fallback"><svg class="ic"><use href="#pi-share"/></svg></span>
          ${art ? `<img src="${esc(art)}" alt="" data-art-img="1" loading="lazy" decoding="async" />` : ''}
        </span>
        <div class="pp-text">
          <div class="pp-title">${esc(title)}${expired ? ' <span class="pp-chip is-warn">Expired</span>' : ''}${owner ? ` <span class="pp-chip">${esc(owner)}</span>` : ''}</div>
          <div class="pp-meta">${meta.map(m => `<span>${esc(m)}</span>`).join('')}</div>
        </div>
        <div class="pp-actions">
          <button type="button" class="btn btn-sm" data-share-copy="${esc(share.id)}" aria-label="Copy link for ${esc(title)}">
            <svg class="ic" aria-hidden="true"><use href="#pi-copy"/></svg><span>Copy link</span>
          </button>
          <a class="icon-btn" href="${esc(share.url || '')}" target="_blank" rel="noopener noreferrer" aria-label="Open ${esc(title)} in a new tab" title="Open link">
            <svg class="ic" aria-hidden="true"><use href="#pi-open"/></svg>
          </a>
          <button type="button" class="icon-btn" data-share-edit="${esc(share.id)}" aria-label="Edit ${esc(title)}" title="Edit">
            <svg class="ic" aria-hidden="true"><use href="#pi-pencil"/></svg>
          </button>
          <button type="button" class="icon-btn is-danger" data-share-delete="${esc(share.id)}" aria-label="Delete ${esc(title)}" title="Delete">
            <svg class="ic" aria-hidden="true"><use href="#pi-trash"/></svg>
          </button>
        </div>
      </li>`;
  }

  function editFormHtml(ctx, share, { canDownload }) {
    const { esc } = ctx;
    const words = expiryWords(share);
    const keepWords = `As it is: ${words[0].toLowerCase()}${words.slice(1)}`;
    const showDownloads = typeof share.downloadable === 'boolean';
    return `
      <form class="pp-form" data-share-form novalidate>
        <p class="pp-note pp-note-lead">A link to <strong>${esc(contentsWords(share))}</strong></p>
        <label class="field">
          <span>Name</span>
          <input type="text" name="description" value="${esc(share.description || '')}" placeholder="Add a name" maxlength="200" />
        </label>
        <div class="settings-card">
          <div class="settings-row">
            <div class="settings-label-wrap">
              <div class="settings-label">Link works until</div>
              <div class="settings-note">${esc(isExpired(share) ? 'This link has run out. Pick a new end to open it again.' : 'After this, the link stops playing.')}</div>
            </div>
            <select class="settings-select pp-select" name="expiry" aria-label="Link works until">
              <option value="keep">${esc(keepWords)}</option>
              ${EXPIRY_CHOICES.map(([key, label]) => `<option value="${key}">${esc(label)}</option>`).join('')}
              <option value="never">Never expires</option>
            </select>
          </div>
          ${showDownloads ? `
          <div class="settings-row">
            <div class="settings-label-wrap">
              <div class="settings-label">Allow downloads</div>
              <div class="settings-note">${esc(canDownload ? 'People with the link can save the files.' : "Your account can't download, so links you share can't either.")}</div>
            </div>
            <label class="switch">
              <input type="checkbox" name="downloadable"${share.downloadable ? ' checked' : ''}${canDownload ? '' : ' disabled'} aria-label="Allow downloads" />
              <span class="switch-track"></span>
            </label>
          </div>` : ''}
        </div>
        <div class="pp-alert" data-share-alert role="alert" hidden></div>
        <div class="pp-form-foot">
          <button type="button" class="btn btn-ghost" data-close-modal="1">Cancel</button>
          <button type="submit" class="btn btn-primary" data-share-save>Save</button>
        </div>
      </form>`;
  }

  async function copyLink(ctx, share) {
    const url = String(share?.url || '');
    if (!url) return;
    if (await pagesKit().copyText(url)) {
      ctx.toast(WORDS.copied);
      return;
    }
    ctx.openModal('Copy this link', `
      <p class="pp-note">${ctx.esc(WORDS.copyBlocked)}</p>
      <div class="share-url-box"><input type="text" readonly value="${ctx.esc(url)}" aria-label="Share link" /></div>`, body => {
      const input = body.querySelector('input');
      input?.focus();
      input?.select();
    });
  }

  function render(ctx) {
    const kit = pagesKit();
    const state = { shares: [], scope: 'mine', username: '', profile: null };
    const stage = ctx.stage();
    if (!stage) return undefined;

    function draw() {
      const { esc } = ctx;
      const others = state.shares.some(s => !isMine(s, state.username));
      const scope = others ? state.scope : 'mine';
      const list = scope === 'all' ? state.shares : state.shares.filter(s => isMine(s, state.username));
      const mineCount = state.shares.filter(s => isMine(s, state.username)).length;
      const pill = (key, label, n) => `<button type="button" class="pill${scope === key ? ' active' : ''}" data-shares-scope="${key}" aria-pressed="${scope === key}">${esc(label)} <span class="pill-count">${esc(n)}</span></button>`;
      const tabs = others
        ? `<div class="pill-bar" role="group" aria-label="Whose links">${pill('mine', 'Yours', mineCount)}${pill('all', "Everyone's", state.shares.length)}</div>`
        : '';
      const countWords = list.length && !tabs ? `<span class="page-count">${esc(kit.plural(list.length, 'link', 'links'))}</span>` : '';
      const controls = tabs || countWords
        ? `<div class="page-controls">${tabs}<span class="spacer"></span>${countWords}</div>`
        : '';
      let body;
      if (list.length) {
        body = `<ul class="pp-list" aria-label="Share links">${list.map(s => rowHtml(ctx, s, { username: state.username, showOwner: scope === 'all' })).join('')}</ul>`;
      } else if (others) {
        body = ctx.stateCard(WORDS.emptyTitle, WORDS.noneOfYours, { icon: 'pi-share' });
      } else {
        body = ctx.stateCard(WORDS.emptyTitle, WORDS.emptyBody, { icon: 'pi-share' });
      }
      stage.innerHTML = `
        <div class="pp-page shares-page" data-shares-page>
          <header class="page-head pp-head">
            <h1>${esc(WORDS.title)}</h1>
            <p class="pp-sub">${esc(scope === 'all' ? WORDS.subAll : WORDS.sub)}</p>
            ${controls}
          </header>
          ${body}
        </div>`;
    }

    function find(id) {
      return state.shares.find(s => String(s.id) === String(id)) || null;
    }

    function openEdit(share, trigger) {
      const canDownload = state.profile?.downloadRole !== false;
      ctx.openModal('Edit share link', editFormHtml(ctx, share, { canDownload }), body => {
        const form = body.querySelector('[data-share-form]');
        const alert = body.querySelector('[data-share-alert]');
        const save = body.querySelector('[data-share-save]');
        form?.addEventListener('submit', async ev => {
          ev.preventDefault();
          const box = form.querySelector('input[name="downloadable"]');
          const params = editParams(share, {
            description: form.querySelector('input[name="description"]')?.value || '',
            expiry: form.querySelector('select[name="expiry"]')?.value || 'keep',
            downloadable: box && !box.disabled ? box.checked : undefined,
          });
          if (save) { save.disabled = true; save.textContent = 'Saving…'; }
          try {
            await ctx.client.call('updateShare', params);
            ctx.closeModal();
            ctx.toast(WORDS.saved);
            await load();
          } catch (err) {
            if (save) { save.disabled = false; save.textContent = 'Save'; }
            if (alert) {
              alert.textContent = kit.errorWords(err) || kit.WORDS.noAnswer;
              alert.hidden = false;
            }
          }
        });
      }, { returnFocusTo: trigger });
    }

    function openDelete(share, trigger) {
      const title = titleOf(share);
      ctx.openModal('Delete this link?', `
        <p class="pp-note pp-note-lead">People who have the link to <strong>${ctx.esc(title)}</strong> won't be able to play it anymore. This can't be undone. Your music stays as it is.</p>
        <div class="pp-alert" data-share-alert role="alert" hidden></div>
        <div class="pp-form-foot">
          <button type="button" class="btn btn-ghost" data-close-modal="1">Cancel</button>
          <button type="button" class="btn btn-danger" data-share-confirm-delete>Delete link</button>
        </div>`, body => {
        const go = body.querySelector('[data-share-confirm-delete]');
        go?.addEventListener('click', async () => {
          go.disabled = true;
          try {
            await ctx.client.call('deleteShare', { id: share.id });
            ctx.closeModal();
            ctx.toast(WORDS.deleted);
            await load();
          } catch (err) {
            go.disabled = false;
            const alert = body.querySelector('[data-share-alert]');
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
      const scopeBtn = ev.target.closest('[data-shares-scope]');
      if (scopeBtn) {
        state.scope = scopeBtn.dataset.sharesScope === 'all' ? 'all' : 'mine';
        draw();
        stage.querySelector(`[data-shares-scope="${state.scope}"]`)?.focus();
        return;
      }
      const copyBtn = ev.target.closest('[data-share-copy]');
      if (copyBtn) {
        copyLink(ctx, find(copyBtn.dataset.shareCopy));
        return;
      }
      const editBtn = ev.target.closest('[data-share-edit]');
      if (editBtn) {
        const share = find(editBtn.dataset.shareEdit);
        if (share) openEdit(share, editBtn);
        return;
      }
      const delBtn = ev.target.closest('[data-share-delete]');
      if (delBtn) {
        const share = find(delBtn.dataset.shareDelete);
        if (share) openDelete(share, delBtn);
      }
    }
    stage.addEventListener('click', onClick, ctx.signal ? { signal: ctx.signal } : undefined);

    async function load() {
      try {
        const env = await ctx.client.call('getShares', {}, null, { signal: ctx.signal });
        if (!ctx.live()) return;
        state.shares = Array.isArray(env?.shares?.share) ? env.shares.share : [];
        draw();
      } catch (err) {
        if (!ctx.live() || err?.aborted) return;
        if (kit.httpStatus(err) === 501) {
          const words = state.profile?.adminRole === true ? WORDS.sharingOffOwner : WORDS.sharingOffBody;
          stage.innerHTML = `<div class="pp-page shares-page">
            <header class="page-head pp-head"><h1>${ctx.esc(WORDS.title)}</h1></header>
            ${ctx.stateCard(WORDS.sharingOff, words, { icon: 'pi-share' })}
          </div>`;
          return;
        }
        stage.innerHTML = `<div class="pp-page shares-page">
          <header class="page-head pp-head"><h1>${ctx.esc(WORDS.title)}</h1></header>
          ${ctx.stateCard("Couldn't load your links", kit.errorWords(err) || kit.WORDS.noAnswer, {
            icon: 'pi-signal',
            tone: 'error',
            action: '<button type="button" class="btn btn-primary" data-shares-retry>Try again</button>',
          })}
        </div>`;
        stage.querySelector('[data-shares-retry]')?.addEventListener('click', () => {
          ctx.setLoading('Loading your links…', 'spinner');
          load();
        });
      }
    }

    ctx.setLoading('Loading your links…', 'spinner');
    return (async () => {
      state.profile = await ctx.profile();
      state.username = String(ctx.client.getSession()?.username || '');
      if (!ctx.live()) return;
      await load();
      if (ctx.live()) ctx.animateStage();
    })();
  }

  root.OctoSharesPage = {
    WORDS,
    EXPIRY_CHOICES,
    expiryWords,
    visitWords,
    contentsWords,
    titleOf,
    isExpired,
    editParams,
    render,
  };
  pagesKit()?.define('shares', { render, nav: 'shares' });
})(typeof window !== 'undefined' ? window : globalThis);
