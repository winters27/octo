// Reordering the queue on a phone by its grip. Press the grip and the row follows the finger, the
// rows around it step aside, and letting go puts the song there. Near the top or bottom edge the
// list scrolls by itself. While a row is held, the list is not drawn again (isDragging); app.js
// asks for a fresh draw once it is let go. A press that never moved changes nothing.
(function (root) {
  'use strict';

  const START_PX = 4;
  const EDGE_PX = 56;
  const EDGE_STEP = 9;

  function targetIndex(rows, from, middle) {
    let to = from;
    rows.forEach((row, i) => {
      const center = row.top + row.height / 2;
      if (i < from && middle < center) to = Math.min(to, i);
      if (i > from && middle > center) to = Math.max(to, i);
    });
    return to;
  }

  function scrollerOf(el, win) {
    for (let at = el; at && at !== win.document?.body; at = at.parentElement) {
      if (at.scrollHeight > at.clientHeight + 1 && /auto|scroll/.test(win.getComputedStyle(at).overflowY)) return at;
    }
    return el;
  }

  function createQueueDrag({ list, win = root, onMove = () => {}, onEnd = () => {} }) {
    let held = null;

    function draw() {
      const { rows, from, els, box } = held;
      const by = held.y - held.startY + (box.scrollTop - held.startScroll);
      const to = targetIndex(rows, from, rows[from].top + rows[from].height / 2 + by);
      held.to = to;
      const step = rows[from].height;
      els.forEach((el, i) => {
        const aside = i > from && i <= to ? -step : i < from && i >= to ? step : 0;
        el.style.transform = i === from ? `translateY(${Math.round(by)}px)` : aside ? `translateY(${aside}px)` : '';
      });
    }

    function edge() {
      if (!held?.moved) return;
      const view = held.box.getBoundingClientRect();
      const way = held.y < view.top + EDGE_PX ? -1 : held.y > view.bottom - EDGE_PX ? 1 : 0;
      const next = Math.max(0, Math.min(held.limit, held.box.scrollTop + way * EDGE_STEP));
      if (way && next !== held.box.scrollTop) {
        held.box.scrollTop = next;
        draw();
      }
      held.frame = win.requestAnimationFrame(edge);
    }

    function press(ev) {
      const grip = ev.target?.closest?.('[data-q-drag]');
      if (!grip || held || ev.button > 0) return;
      const els = [...list.querySelectorAll('.q-item')];
      const from = els.indexOf(grip.closest('.q-item'));
      if (from < 0) return;
      ev.preventDefault();
      const box = scrollerOf(list, win);
      held = {
        id: ev.pointerId,
        els,
        from,
        to: from,
        box,
        limit: box.scrollHeight - box.clientHeight,
        moved: false,
        frame: 0,
        startY: ev.clientY,
        y: ev.clientY,
        startScroll: box.scrollTop,
        rows: els.map(el => {
          const r = el.getBoundingClientRect();
          return { top: r.top, height: r.height };
        }),
      };
      grip.setPointerCapture?.(ev.pointerId);
    }

    function move(ev) {
      if (!held || ev.pointerId !== held.id) return;
      held.y = ev.clientY;
      if (!held.moved) {
        if (Math.abs(held.y - held.startY) < START_PX) return;
        held.moved = true;
        list.classList.add('is-sorting');
        held.els[held.from].classList.add('is-held');
        held.frame = win.requestAnimationFrame(edge);
      }
      draw();
    }

    function drop(ev, keep) {
      if (!held || ev.pointerId !== held.id) return;
      const { from, to, moved, els, frame } = held;
      held = null;
      if (!moved) return;
      win.cancelAnimationFrame(frame);
      list.classList.remove('is-sorting');
      els[from].classList.remove('is-held');
      els.forEach(el => { el.style.transform = ''; });
      if (keep && to !== from) onMove(from, to);
      onEnd();
    }

    list.addEventListener('pointerdown', press);
    list.addEventListener('pointermove', move);
    list.addEventListener('pointerup', ev => drop(ev, true));
    list.addEventListener('pointercancel', ev => drop(ev, false));
    list.addEventListener('click', ev => {
      if (ev.target?.closest?.('[data-q-drag]')) ev.stopImmediatePropagation();
    }, true);

    return { isDragging: () => Boolean(held?.moved) };
  }

  root.OctoQueueDrag = { createQueueDrag, targetIndex };
})(typeof window !== 'undefined' ? window : globalThis);
