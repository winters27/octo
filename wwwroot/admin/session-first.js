/*
 * Loaded first in the dashboard's head. It asks who is signed in while the styles and the other
 * scripts are still on their way, and keeps the dashboard out of sight (html[data-session], in
 * admin.css) until the answer is that it may show. With nobody signed in the sign-in's horizon
 * shows at once, and its form when admin.js puts the sign-in up. admin.js reads this same answer instead of asking again; no answer in
 * ten seconds counts as nobody signed in.
 */
(function () {
  'use strict';

  var page = document.documentElement;
  page.setAttribute('data-session', 'asking');

  var first = fetch('/api/admin/browse/session', { credentials: 'same-origin', signal: AbortSignal.timeout(10000) })
    .then(function (reply) { return reply.json(); })
    .catch(function () { return {}; })
    .then(function (session) {
      if (session.signedIn || session.signInOff) page.removeAttribute('data-session');
      else page.setAttribute('data-session', session.needsBootstrap ? 'sign-in first-admin' : 'sign-in');
      return session;
    });

  window.OctoSession = {
    first: first,
    show: function () { page.removeAttribute('data-session'); },
  };
})();
