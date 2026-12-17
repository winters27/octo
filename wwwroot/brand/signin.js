/*
 * What the sign-in pages in Horizon (signin.css) share: the eye that shows a password, the
 * checking state, where an error goes, and one speck of grain per device pixel at any zoom.
 * Each page keeps its own calls and words.
 */
(function () {
  'use strict';

  var S = (window.OctoSignIn = {});

  var WORDS = {
    strings: {
      'shared.signin.show_password': 'Show password',
      'shared.signin.hide_password': 'Hide password',
      'shared.signin.show_api_key': 'Show API key',
      'shared.signin.hide_api_key': 'Hide API key'
    },
    plurals: {}
  };

  function say(key) {
    return window.OctoI18n ? window.OctoI18n.t(key) : WORDS.strings[key];
  }

  function rowInput(eye) {
    var row = eye.closest('.hz-row');
    return row && row.querySelector('input');
  }

  function eyeLabel(eye, shown) {
    var password = (eye.getAttribute('data-hz-eye') || 'password') === 'password';
    if (password) return say(shown ? 'shared.signin.hide_password' : 'shared.signin.show_password');
    return say(shown ? 'shared.signin.hide_api_key' : 'shared.signin.show_api_key');
  }

  function showWords(eye, input, shown) {
    var caret = input.selectionStart;
    input.type = shown ? 'text' : 'password';
    eye.setAttribute('aria-pressed', String(shown));
    eye.setAttribute('aria-label', eyeLabel(eye, shown));
    if (document.activeElement === input && caret !== null) input.setSelectionRange(caret, caret);
  }

  // Every password typed under an eye is hidden again, so nothing stays on screen and the
  // browser offers to save it.
  S.hide = function (form) {
    form.querySelectorAll('[data-hz-eye][aria-pressed="true"]').forEach(function (eye) {
      var input = rowInput(eye);
      if (input) showWords(eye, input, false);
    });
  };

  // The form is being checked, or no longer is: the light runs along the horizon, the button says
  // so and can't be pressed twice.
  S.busy = function (form, button, words) {
    var busy = Boolean(words);
    if (busy) {
      S.hide(form);
      form.setAttribute('aria-busy', 'true');
      button.setAttribute('data-hz-words', button.textContent);
      button.textContent = words;
    } else {
      form.removeAttribute('aria-busy');
      if (button.hasAttribute('data-hz-words')) button.textContent = button.getAttribute('data-hz-words');
      button.removeAttribute('data-hz-words');
    }
    button.disabled = busy;
  };

  // The words with a full stop, whoever sent them, each sentence in its own box: a line that has
  // to break breaks between sentences first. A hyphenated word never breaks across lines.
  function sentences(words) {
    var text = String(words || '').trim().replace(/(\p{L})-(?=\p{L})/gu, '$1‑');
    if (!text) return [];
    return text.replace(/[^.!?]$/, '$&.').replace(/([.!?]) +/g, '$1\n').split('\n');
  }

  // Puts `words` in `error`. Given the `field` they are about, they sit in that row where what
  // was typed was, until the next letter; words too long for the row go under the button.
  S.say = function (error, words, field) {
    var form = error.closest('form');
    form.querySelectorAll('[aria-invalid="true"]').forEach(function (input) { input.removeAttribute('aria-invalid'); });
    error.classList.remove('in-row');
    error.hidden = !words;
    error.textContent = '';
    sentences(words).forEach(function (sentence, at) {
      var part = document.createElement('span');
      part.textContent = sentence;
      error.append(at ? ' ' : '', part);
    });
    if (!words || !field) return;
    field.setAttribute('aria-invalid', 'true');
    field.addEventListener('input', function () { S.say(error, ''); }, { once: true });
    if (field.value || !field.closest('.hz-row:last-child')) return;
    error.classList.add('in-row');
    if (error.scrollWidth <= error.clientWidth) return;
    error.classList.remove('in-row');
    field.removeAttribute('aria-invalid');
  };

  document.addEventListener('click', function (event) {
    var eye = event.target.closest && event.target.closest('[data-hz-eye]');
    var input = eye && rowInput(eye);
    if (input) showWords(eye, input, input.type === 'password');
  });

  // The stylesheet knows the common screens; browser zoom makes every size in between.
  function matchScreen() {
    var density = window.devicePixelRatio || 1;
    document.documentElement.style.setProperty('--hz-dpr', String(density));
    window.matchMedia(`(resolution: ${density}dppx)`).addEventListener('change', matchScreen, { once: true });
  }
  matchScreen();
})();
