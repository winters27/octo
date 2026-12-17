/*
 * The page a sign-in hand-over QR code opens on a new device:
 * /family/signin#t=<token>&k=<key>&s=<server>&h=<home>, with `u=<username>` when the app adds
 * it. Everything stays in the part after #, which browsers never send to a server, and this
 * page sends nothing either: it hands the same values to the Octo app, which redeems the token
 * and opens the sealed sign-in with the key.
 *
 * On Android the app opens at once through an intent link that comes back here (with back=1)
 * when Octo is not installed; on a computer the page offers Open in Octo. Without Octo, it shows
 * the server (and username) to type into any other app with the password.
 */
(function () {
  'use strict';

  var F = window.OctoFamily;
  var el = F.el;
  var root = document.getElementById('signin');

  var fragment = location.hash.replace(/^#/, '');
  var p = new URLSearchParams(fragment);
  var token = p.get('t') || '';
  var key = p.get('k') || '';
  var server = p.get('s') || location.origin;
  var home = p.get('h') || '';
  var username = p.get('u') || '';
  var back = p.has('back');
  var ready = false;
  window.OctoI18n.start({ render: speak });
  // The key should not stay in the address bar or the history once read.
  if (fragment) history.replaceState(null, '', location.pathname);

  function card() {
    var node = el('section', { class: 'info-card fam-card' });
    for (var i = 0; i < arguments.length; i++) F.append(node, arguments[i]);
    return node;
  }

  function heading(text, lede) {
    return [el('h1', { class: 'hz-title', tabindex: '-1' }, text), el('p', { class: 'hz-sub' }, lede)];
  }

  // What the Octo app takes: the hand-over token, the key, the server and the home address.
  function handOverQuery() {
    var q = new URLSearchParams();
    q.set('t', token);
    q.set('k', key);
    q.set('s', server);
    if (home) q.set('h', home);
    if (username) q.set('u', username);
    return q.toString();
  }

  function openLink() {
    var platform = F.platform();
    if (platform === 'android') {
      var fallback = location.origin + '/family/signin#' + handOverQuery() + '&back=1';
      return F.intentLink('handover', handOverQuery(), fallback);
    }
    return 'octo://handover?' + handOverQuery();
  }

  function otherApp() {
    var rows = [F.row(F.t('family.login.server'), server, { copy: F.t('family.login.copy_server') })];
    if (home && home !== server) rows.push(F.row(F.t('family.handover.at_home'), home, { copy: F.t('family.login.copy_home') }));
    rows.push(username
      ? F.row(F.t('family.login.username'), username, { copy: F.t('family.login.copy_username') })
      : F.row(F.t('family.login.username'), F.t('family.handover.your_username'), { plain: true }));
    rows.push(F.row(F.t('family.login.password'), F.t('family.login.password_chosen'), { plain: true }));
    return card(
      el('h2', { class: 'info-card-title' }, F.t('family.handover.other_app')),
      el('p', { class: 'fam-card-desc' }, F.t('family.handover.other_app_line')),
      el('div', { class: 'fam-gap fam-pop-stack' },
        F.table.apply(null, rows),
        el('section', { class: 'fam-pop-block' },
          el('h3', { class: 'fam-cap' }, F.t('family.handover.steps')),
          F.appList(null))));
  }

  function render(fresh) {
    if (root) root.removeAttribute('aria-busy');
    if (!token || !key) {
      F.clear(root);
      F.append(root, [
        heading(F.t('family.handover.incomplete_title'), F.t('family.handover.incomplete_line')),
        el('a', { class: 'hz-go hz-solo', href: '/family/' }, F.t('family.handover.open_page'))
      ]);
      return;
    }
    var link = openLink();
    F.clear(root);
    F.append(root, [
      heading(F.t('family.handover.title'), F.t('family.handover.line', { host: hostOf(server) })),
      el('a', { class: 'hz-go hz-solo', href: link }, F.t('family.common.open_in_octo')),
      el('p', { class: 'hz-help' }, back
        ? F.around('family.handover.not_opened', 'lead', el('strong', null, F.t('family.handover.not_opened_lead')))
        : F.t('family.handover.nothing_happens')),
      el('div', { class: 'hz-wide' },
        card(
          el('h2', { class: 'info-card-title' }, F.t('family.handover.next')),
          el('ol', { class: 'fam-steps fam-gap' },
            el('li', null, F.t('family.handover.next_open')),
            el('li', null, F.t('family.handover.next_allow')),
            el('li', null, F.t('family.handover.next_done')))),
        card(el('h2', { class: 'info-card-title' }, F.t('family.join.get_octo')), el('div', { class: 'fam-gap' }, F.getOcto())),
        otherApp())
    ]);
    var h1 = root.querySelector('h1');
    if (h1) h1.focus({ preventScroll: true });
    // Opens the app at once on Android; without it, Android comes back here with back=1.
    if (fresh && F.platform() === 'android' && !back) location.href = link;
  }

  function hostOf(url) {
    try { return new URL(url).host; } catch (e) { return url; }
  }

  function speak() {
    F.speakPage(F.t('family.handover.title'));
    if (!ready) {
      ready = true;
      F.pageGlobe();
      render(true);
      return;
    }
    render(false);
  }
})();
