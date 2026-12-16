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
    return el('ol', { class: 'hz-steps', role: 'img', 'aria-label': 'Step ' + step + ' of ' + STEPS }, bars);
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
    var name = el('input', { id: 'name', autocomplete: 'name' });
    var pass = el('input', { id: 'password', type: 'password', autocomplete: 'new-password', minlength: 8, required: true });
    var again = el('input', { id: 'password-again', type: 'password', autocomplete: 'new-password', minlength: 8, required: true });
    var error = el('p', { class: 'hz-error', role: 'alert' });
    var button = el('button', { class: 'hz-go', type: 'submit' }, 'Continue');
    var form = el('form', { class: 'hz-form', onsubmit: async function (e) {
      e.preventDefault();
      sign.say(error, '');
      if (pass.value !== again.value) {
        again.value = '';
        sign.say(error, 'Not the same. Type it again.', again);
        again.focus();
        return;
      }
      sign.busy(form, button, 'Setting up');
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
      F.fieldRow('The name your family sees', 'name', name),
      F.fieldRow('Choose a password', 'lock', pass),
      F.fieldRow('Type it again', 'again', again)),
    F.strengthHint(pass, 'hz-hint'),
    error,
    button);
    show([
      progress(1),
      heading('Welcome to Octo', 'You’re invited to listen at ' + location.host + '. Choose your name and a password.'),
      form,
      el('p', { class: 'hz-help' }, 'Your username and this password are your login for Octo and any other music app.')
    ]);
  }

  // ── Step 2: your login ───────────────────────────────────────────────────────────────
  async function renderLogin(name) {
    var title = 'You’re in, ' + name;
    show([
      progress(2),
      heading(title, 'Getting your login ready.'),
      el('section', { class: 'fam-page-skel hz-wide', 'aria-busy': 'true', 'aria-label': 'Loading' },
        el('span', { class: 'fam-skel fam-skel-card' }))
    ], true);
    var reply = await F.api('GET', '/me/login');
    if (!reply.ok) {
      show([
        progress(2),
        heading(title, 'Your login is on your Family page.'),
        go('Open my Family page', '/family/#/account')
      ]);
      return;
    }
    show([
      progress(2),
      heading(title, 'Use this login in Octo or any Subsonic app, on as many devices as you like.'),
      el('div', { class: 'hz-wide' },
        card(
          el('h2', { class: 'info-card-title' }, 'Your login'),
          el('div', { class: 'fam-gap' }, F.loginCard(reply.data, { passwordWords: 'The one you just chose' }))),
        card(el('h2', { class: 'info-card-title' }, 'Get Octo'), el('div', { class: 'fam-gap' }, F.getOcto()))),
      el('button', { class: 'hz-go hz-solo', type: 'button', onclick: function () { renderDone(name); } }, 'Done'),
      el('p', { class: 'hz-help' }, 'Your login, devices and audio quality are always on ', el('a', { href: '/family/#/account' }, 'your Family page'), '.')
    ], true);
  }

  // ── Step 3: done ─────────────────────────────────────────────────────────────────────
  async function renderDone(name) {
    var replies = await Promise.all([F.api('GET', '/session'), F.api('GET', '/me')]);
    var session = replies[0].ok ? replies[0].data : {};
    var me = replies[1].ok ? replies[1].data : {};
    if (session.importPlaylists === true && !(me.listsImported > 0)) {
      show([
        progress(3),
        heading('You’re all set', 'Welcome, ' + name + '. Next, bring your music over from Apple Music, Spotify and more.'),
        go('Bring my music', '/family/#/import'),
        el('p', { class: 'hz-help' }, el('a', { href: '/family/' }, 'Open my Family page'))
      ]);
      return;
    }
    show([
      progress(3),
      heading('You’re all set', 'Welcome, ' + name + '. Your music is ready on every app you sign in to.'),
      go('Open my Family page', '/family/'),
      el('p', { class: 'hz-help' }, 'Heart songs in your app to save them. Your login, devices, plan and audio quality are on your Family page.')
    ]);
  }

  // ── Start ────────────────────────────────────────────────────────────────────────────
  function start() {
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
        heading('This link no longer works', 'Family codes are gone: everyone has one login now. Sign in on any app with the server, your username and your password.'),
        go('Open the Family page', '/family/')
      ]);
      return;
    }
    show([
      heading('This link isn’t complete', 'Ask for a new link, or sign in on the Family page.'),
      go('Open the Family page', '/family/')
    ]);
  }

  window.addEventListener('hashchange', start);
  start();
})();
