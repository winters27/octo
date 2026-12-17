/*
 * The page an invite link or QR code opens: /family/join#invite=<token> sets up a person's login
 * (or a new password after a reset). The token stays in the part after #, which browsers never
 * send to a server.
 *
 * Three steps: 1 your name and a password, 2 your login (the server, username and password to
 * use in any app, with each app's steps), 3 done.
 */
(function () {
  'use strict';

  var F = window.OctoFamily;
  var sign = window.OctoSignIn;
  var el = F.el;
  var page = document.querySelector('.hz');
  var root = document.getElementById('join');

  var STEPS = 3;
  var redraw = null;

  function params() {
    return new URLSearchParams(location.hash.replace(/^#/, ''));
  }

  function card() {
    var node = el('section', { class: 'info-card fam-card' });
    for (var i = 0; i < arguments.length; i++) F.append(node, arguments[i]);
    return node;
  }

  function heading(text, lede) {
    return [el('h1', { class: 'hz-title', tabindex: '-1' }, text), lede ? el('p', { class: 'hz-sub' }, lede) : null];
  }

  function progress(step) {
    var bars = [];
    for (var n = 1; n <= STEPS; n++) bars.push(el('li', { class: n <= step ? 'on' : null, 'aria-current': n === step ? 'step' : null }));
    return el('ol', { class: 'hz-steps', role: 'img', 'aria-label': F.t('family.join.step', { step: step, steps: STEPS }) }, bars);
  }

  function go(words, href) {
    return el('a', { class: 'hz-go hz-solo', href: href }, words);
  }

  // Draws a step. A `long` one has more under its heading than a form, so its horizon sits higher.
  function show(parts, long) {
    F.clear(root);
    F.append(root, parts);
    root.removeAttribute('aria-busy');
    page.classList.toggle('hz-long', Boolean(long));
    window.scrollTo(0, 0);
    var h1 = root.querySelector('h1');
    if (h1) h1.focus({ preventScroll: true });
  }

  // ── Step 1: your name and password ───────────────────────────────────────────────────
  function renderInvite(token) {
    redraw = function () { renderInvite(token); };
    var name = el('input', { id: 'name', autocomplete: 'name' });
    var pass = el('input', { id: 'password', type: 'password', autocomplete: 'new-password', minlength: 8, required: true });
    var again = el('input', { id: 'password-again', type: 'password', autocomplete: 'new-password', minlength: 8, required: true });
    var error = el('p', { class: 'hz-error', role: 'alert' });
    var button = el('button', { class: 'hz-go', type: 'submit' }, F.t('family.join.continue'));
    var form = el('form', { class: 'hz-form', onsubmit: async function (e) {
      e.preventDefault();
      sign.say(error, '');
      if (pass.value !== again.value) {
        again.value = '';
        sign.say(error, F.t('family.join.not_same'), again);
        again.focus();
        return;
      }
      sign.busy(form, button, F.t('family.join.setting_up'));
      var reply = await F.api('POST', '/join', { token: token, password: pass.value, displayName: name.value.trim() || null });
      sign.busy(form, button, '');
      if (!reply.ok) {
        sign.say(error, F.errorOf(reply));
        return;
      }
      // The link is used up; the address bar should not keep it.
      history.replaceState(null, '', '/family/join#joined');
      renderLogin(name.value.trim() || reply.data.username);
    } },
    el('div', { class: 'hz-fields hz-group' },
      F.fieldRow(F.t('family.join.name_label'), 'name', name),
      F.fieldRow(F.t('family.join.password_label'), 'lock', pass),
      F.fieldRow(F.t('family.join.again_label'), 'again', again)),
    F.strengthHint(pass, 'hz-hint'),
    error,
    button);
    show([
      progress(1),
      heading(F.t('family.join.welcome'), F.t('family.join.invited', { host: location.host })),
      form,
      el('p', { class: 'hz-help' }, F.t('family.join.login_help'))
    ]);
  }

  // ── Step 2: your login ───────────────────────────────────────────────────────────────
  async function renderLogin(name) {
    redraw = function () { renderLogin(name); };
    var title = F.t('family.join.in', { name: name });
    show([
      progress(2),
      heading(title, F.t('family.join.login_getting')),
      el('section', { class: 'fam-page-skel hz-wide', 'aria-busy': 'true', 'aria-label': F.t('family.join.loading') },
        el('span', { class: 'fam-skel fam-skel-card' }))
    ], true);
    var reply = await F.api('GET', '/me/login');
    if (!reply.ok) {
      show([
        progress(2),
        heading(title, F.t('family.join.login_on_page')),
        go(F.t('family.join.open_my_page'), '/family/#/account')
      ]);
      return;
    }
    show([
      progress(2),
      heading(title, F.t('family.join.login_use')),
      el('div', { class: 'hz-wide' },
        card(
          el('h2', { class: 'info-card-title' }, F.t('family.join.login_title')),
          el('div', { class: 'fam-gap' }, F.loginCard(reply.data, { passwordWords: F.t('family.join.password_just_chosen') }))),
        card(el('h2', { class: 'info-card-title' }, F.t('family.join.get_octo')), el('div', { class: 'fam-gap' }, F.getOcto()))),
      el('button', { class: 'hz-go hz-solo', type: 'button', onclick: function () { renderDone(name); } }, F.t('family.join.done')),
      el('p', { class: 'hz-help' }, F.around('family.join.always_on', 'link', el('a', { href: '/family/#/account' }, F.t('family.join.your_page'))))
    ], true);
  }

  // ── Step 3: done ─────────────────────────────────────────────────────────────────────
  async function renderDone(name) {
    redraw = function () { renderDone(name); };
    var replies = await Promise.all([F.api('GET', '/session'), F.api('GET', '/me')]);
    var session = replies[0].ok ? replies[0].data : {};
    var me = replies[1].ok ? replies[1].data : {};
    if (session.importPlaylists === true && !(me.listsImported > 0)) {
      show([
        progress(3),
        heading(F.t('family.join.all_set'), F.t('family.join.welcome_bring', { name: name })),
        go(F.t('family.join.bring'), '/family/#/import'),
        el('p', { class: 'hz-help' }, el('a', { href: '/family/' }, F.t('family.join.open_my_page')))
      ]);
      return;
    }
    show([
      progress(3),
      heading(F.t('family.join.all_set'), F.t('family.join.welcome_ready', { name: name })),
      go(F.t('family.join.open_my_page'), '/family/'),
      el('p', { class: 'hz-help' }, F.t('family.join.heart_help'))
    ]);
  }

  // ── Start ────────────────────────────────────────────────────────────────────────────
  function start() {
    redraw = start;
    var p = params();
    var invite = p.get('invite');
    if (invite) return renderInvite(invite);
    if (p.has('joined')) {
      F.api('GET', '/session').then(function (reply) {
        if (reply.ok) renderLogin(reply.data.displayName || reply.data.username);
        else location.replace('/family/');
      });
      return;
    }
    if (p.get('c')) {
      show([
        heading(F.t('family.join.gone_title'), F.t('family.join.gone_line')),
        go(F.t('family.join.open_page'), '/family/')
      ]);
      return;
    }
    show([
      heading(F.t('family.join.incomplete_title'), F.t('family.join.incomplete_line')),
      go(F.t('family.join.open_page'), '/family/')
    ]);
  }

  function speak() {
    F.speakPage(F.t('family.join.page_title'));
    if (redraw) return redraw();
    F.pageGlobe();
    window.addEventListener('hashchange', start);
    start();
  }

  window.OctoI18n.start({ render: speak });
})();
