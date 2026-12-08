// Guardrails for Web Admin & Family CSS stacking scale, Top-Layer toast promotion,
// WCAG 2.1 AA 4.5:1 contrast floor, and mobile 44px touch targets.
//
//   node --test octo/wwwroot/admin/tests/layers_and_contrast.test.mjs

import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const adminDir = fileURLToPath(new URL('..', import.meta.url));
const familyDir = fileURLToPath(new URL('../../family', import.meta.url));

function stripComments(css) {
  return css.replace(/\/\*[\s\S]*?\*\//g, '');
}

function cssFiles(dir) {
  return readdirSync(dir)
    .filter(name => name.endsWith('.css'))
    .map(name => ({ name, path: join(dir, name), text: readFileSync(join(dir, name), 'utf8') }));
}

function parseColor(raw) {
  const s = raw.trim();
  const hex = /^#([0-9a-f]{3}|[0-9a-f]{6})$/i.exec(s);
  if (hex) {
    const h = hex[1].length === 3
      ? hex[1].split('').map(c => c + c).join('')
      : hex[1];
    return [
      parseInt(h.slice(0, 2), 16),
      parseInt(h.slice(2, 4), 16),
      parseInt(h.slice(4, 6), 16),
      1,
    ];
  }
  const rgba = /^rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)(?:\s*,\s*([0-9.]+))?\s*\)$/i.exec(s);
  if (rgba) {
    return [Number(rgba[1]), Number(rgba[2]), Number(rgba[3]), rgba[4] !== undefined ? Number(rgba[4]) : 1];
  }
  throw new Error(`Unsupported color token format: ${raw}`);
}

function blend(fg, bg) {
  const a = fg[3];
  return [
    fg[0] * a + bg[0] * (1 - a),
    fg[1] * a + bg[1] * (1 - a),
    fg[2] * a + bg[2] * (1 - a),
    1,
  ];
}

function luminance([r, g, b]) {
  const lin = v => {
    const n = v / 255;
    return n <= 0.03928 ? n / 12.92 : Math.pow((n + 0.055) / 1.055, 2.4);
  };
  return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
}

function contrastRatio(fg, bg) {
  const l1 = luminance(blend(fg, bg));
  const l2 = luminance(bg);
  const [hi, lo] = l1 >= l2 ? [l1, l2] : [l2, l1];
  return (hi + 0.05) / (lo + 0.05);
}

function readTokens(cssBlock) {
  const tokens = {};
  for (const m of cssBlock.matchAll(/(--[a-z0-9-]+)\s*:\s*([^;]+);/gi)) {
    tokens[m[1]] = m[2].trim();
  }
  return tokens;
}

test('all Admin and Family CSS z-index declarations use centralized --z-* tokens', () => {
  const files = [...cssFiles(adminDir), ...cssFiles(familyDir)];
  assert.ok(files.length >= 2);
  const violations = [];
  for (const file of files) {
    const clean = stripComments(file.text);
    for (const m of clean.matchAll(/z-index\s*:\s*([^;}\n]+)/gi)) {
      const value = m[1].trim();
      if (!/^var\(--z-[a-z0-9-]+\)$/i.test(value)) {
        violations.push(`${file.name}: z-index: ${value}`);
      }
    }
  }
  assert.deepEqual(violations, [], `Found raw z-index literals:\n${violations.join('\n')}`);
});

test('centralized --z-* layer scale is strictly monotonic and keeps toast above gate and modal', () => {
  const adminCss = stripComments(readFileSync(join(adminDir, 'admin.css'), 'utf8'));
  const rootMatch = /:root\s*\{([\s\S]*?)\n\}/.exec(adminCss);
  assert.ok(rootMatch, ':root block found in admin.css');
  const tokens = readTokens(rootMatch[1]);
  const order = [
    '--z-ambient',
    '--z-base',
    '--z-raised',
    '--z-sticky',
    '--z-sticky-high',
    '--z-tooltip',
    '--z-topbar',
    '--z-sidebar',
    '--z-drawer-scrim',
    '--z-drawer',
    '--z-modal',
    '--z-gate',
    '--z-toast',
    '--z-drag',
  ];
  let prev = -Infinity;
  for (const name of order) {
    assert.ok(name in tokens, `missing layer token ${name}`);
    const value = Number(tokens[name]);
    assert.ok(Number.isFinite(value), `${name} must be numeric, got ${tokens[name]}`);
    assert.ok(value > prev, `layer token ${name} (${value}) must exceed previous (${prev})`);
    prev = value;
  }
});

test('Family pages with native <dialog> declare popover="manual" on #toast and promote it in common.js', () => {
  for (const page of ['index.html', 'join.html', 'signin.html']) {
    const html = readFileSync(join(familyDir, page), 'utf8');
    if (html.includes('<dialog')) {
      assert.match(
        html,
        /<div\b[^>]*\bid="toast"[^>]*\bpopover="manual"|<div\b[^>]*\bpopover="manual"[^>]*\bid="toast"/i,
        `${page} must mark #toast with popover="manual" so toasts sit above showModal() dialogs`,
      );
    }
  }
  const commonJs = readFileSync(join(familyDir, 'common.js'), 'utf8');
  assert.match(commonJs, /showPopover\s*\(\s*\)/, 'common.js must promote #toast via showPopover()');
});

test('dark and light ink/muted tokens meet WCAG 2.1 4.5:1 AA contrast and --text-faint stays off real labels', () => {
  const adminCss = stripComments(readFileSync(join(adminDir, 'admin.css'), 'utf8'));
  const familyCss = stripComments(readFileSync(join(familyDir, 'family.css'), 'utf8'));

  const darkRoot = /:root\s*\{([\s\S]*?)\n\}/.exec(adminCss);
  assert.ok(darkRoot);
  const dark = readTokens(darkRoot[1]);
  const darkPage = parseColor(dark['--page']);
  const darkAmb = parseColor(dark['--amb-1']);
  const ambAlpha = Number(dark['--amb-strength'] || '0.4');
  const darkLitBg = blend([darkAmb[0], darkAmb[1], darkAmb[2], ambAlpha], darkPage);
  const darkGlassBg = blend(parseColor(dark['--glass']), darkLitBg);

  for (const name of ['--ink', '--ink-1', '--ink-2', '--text-secondary', '--text-muted']) {
    const ratio = contrastRatio(parseColor(dark[name]), darkGlassBg);
    assert.ok(ratio >= 4.5, `dark ${name} contrast ${ratio.toFixed(2)}:1 is below 4.5:1`);
  }

  const lightMedia = /@media\s*\(\s*prefers-color-scheme\s*:\s*light\s*\)\s*\{\s*:root\s*\{([\s\S]*?)\n\s*\}/.exec(familyCss);
  assert.ok(lightMedia, 'light mode :root block found in family.css');
  const light = readTokens(lightMedia[1]);
  const lightPage = parseColor(light['--page']);
  const lightAmb = parseColor(light['--amb-1']);
  const lightAmbBg = blend([lightAmb[0], lightAmb[1], lightAmb[2], Number(light['--amb-strength'] || '0.6')], lightPage);
  const lightGlassBg = blend(parseColor(light['--glass']), lightAmbBg);
  const lightSurface = parseColor(light['--surface']);

  for (const name of ['--ink', '--ink-1', '--ink-2', '--text-secondary', '--text-muted']) {
    const onSurface = contrastRatio(parseColor(light[name]), lightSurface);
    const onGlass = contrastRatio(parseColor(light[name]), lightGlassBg);
    assert.ok(onSurface >= 4.5, `light ${name} on surface contrast ${onSurface.toFixed(2)}:1 is below 4.5:1`);
    assert.ok(onGlass >= 4.5, `light ${name} on glass contrast ${onGlass.toFixed(2)}:1 is below 4.5:1`);
  }

  const forbiddenFaint = [
    '.sidebar-nav-label',
    '.fam-group-title',
    '.fam-progress li',
    '.update-steps li',
    '.imp-phases li',
    '.now-kicker.quiet',
    '.chart-status-note',
  ];
  const combined = adminCss + '\n' + familyCss;
  for (const selector of forbiddenFaint) {
    const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const re = new RegExp(`${escaped}\\s*\\{[^}]*color\\s*:\\s*var\\(--text-faint\\)`, 'i');
    assert.ok(!re.test(combined), `${selector} must not use --text-faint for real UI copy`);
  }
});

function parseVerticalInsetExpansion(decls) {
  const m = /(?:^|;)\s*inset\s*:\s*([^;]+)/i.exec(decls);
  if (!m) return 0;
  const parts = m[1].trim().split(/\s+/).map(p => {
    const n = /^(-?\d+(?:\.\d+)?)px$/i.exec(p);
    return n ? Number(n[1]) : 0;
  });
  const top = parts[0] ?? 0;
  const bottom = parts.length >= 3 ? parts[2] : top;
  return Math.max(0, -top) + Math.max(0, -bottom);
}

function hasPositionedHost(selector, mediaRules, fullCss) {
  const positioned = /(?:^|;)\s*position\s*:\s*(?:relative|absolute|fixed|sticky)\b/i;
  if (mediaRules.some(r => r.targets.includes(selector) && positioned.test(r.decls))) {
    return true;
  }
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const baseRe = new RegExp(`(?:^|[},\\n])\\s*${escaped}\\s*\\{([^{}]*)\\}`, 'gi');
  for (const m of fullCss.matchAll(baseRe)) {
    if (positioned.test(m[1])) return true;
  }
  return false;
}

test('mobile and coarse-pointer button rules preserve the 44px touch hit target floor without bloated visuals', () => {
  const adminCss = stripComments(readFileSync(join(adminDir, 'admin.css'), 'utf8'));
  const familyCss = stripComments(readFileSync(join(familyDir, 'family.css'), 'utf8'));
  const combinedCss = `${adminCss}\n${familyCss}`;
  const files = [
    { name: 'admin.css', text: adminCss },
    { name: 'family.css', text: familyCss },
  ];
  const violations = [];
  const familyPhoneRules = [];
  for (const file of files) {
    const mediaRe = /@media\s*\(([^)]*(?:pointer\s*:\s*coarse|max-width\s*:\s*(?:600|760)px)[^)]*)\)\s*\{([\s\S]*?)\n\}/gi;
    for (const block of file.text.matchAll(mediaRe)) {
      const cond = block[1].trim();
      const body = block[2];
      const rules = [...body.matchAll(/([^{}]+)\{([^{}]+)\}/g)].map(r => ({
        sel: r[1].trim(),
        targets: r[1].trim().split(',').map(s => s.trim()),
        decls: r[2],
      }));
      if (file.name === 'family.css' && /max-width\s*:\s*600px/i.test(cond)) {
        familyPhoneRules.push(...rules);
      }
      const pseudoExpansion = new Map();
      for (const r of rules) {
        const exp = parseVerticalInsetExpansion(r.decls);
        if (exp <= 0) continue;
        for (const t of r.targets) {
          const base = t.replace(/::(?:before|after)\s*$/i, '').trim();
          if (base !== t) {
            pseudoExpansion.set(base, Math.max(pseudoExpansion.get(base) || 0, exp));
            if (!hasPositionedHost(base, rules, combinedCss)) {
              violations.push(
                `${file.name} (${cond}): ${t} expands hit area with inset, but host "${base}" is not positioned (relative/absolute/fixed/sticky)`
              );
            }
          }
        }
      }
      for (const r of rules) {
        const buttonTargets = r.targets.filter(t =>
          /(?:\.btn(?:-icon)?|\.seg\s+button|\.fam-close|\.pass-zoom\s+button)\s*$/.test(t)
        );
        if (buttonTargets.length === 0) continue;
        for (const prop of r.decls.matchAll(/(?:^|;)\s*(min-height|height)\s*:\s*(\d+)px/gi)) {
          const px = Number(prop[2]);
          if (px > 0 && px < 44) {
            for (const target of buttonTargets) {
              const exp = pseudoExpansion.get(target) || 0;
              const effective = px + exp;
              if (effective < 44) {
                violations.push(
                  `${file.name} (${cond}): ${target} { ${prop[1]}: ${px}px } effective hit height ${effective}px < 44px`
                );
              }
              if (exp > 0 && px > 40) {
                violations.push(
                  `${file.name} (${cond}): ${target} visual ${prop[1]}: ${px}px exceeds compact 40px cap`
                );
              }
            }
          }
        }
      }
    }
  }

  // On touch phones, admin.css sets @media (pointer: coarse) { .btn { min-height: 44px } .seg button { min-height: 40px } }.
  // Compact Family phone controls must reset min-height: 0 so they keep their compact visual box
  // while their ::after negative inset provides the full >= 44px touch target.
  const requiredCompactPhoneControls = [
    { selector: '.fam-pop .fam-close', maxVisualHeight: 32 },
    { selector: '.fam-pop-foot .btn', maxVisualHeight: 40 },
    { selector: '.fam-pop-top .seg button', maxVisualHeight: 30 },
  ];
  for (const { selector, maxVisualHeight } of requiredCompactPhoneControls) {
    const matched = familyPhoneRules.filter(r => r.targets.includes(selector));
    assert.ok(
      matched.length > 0,
      `family.css @media (max-width: 600px) must style ${selector}`,
    );
    const decls = matched.map(r => r.decls).join(';');
    if (!/(?:^|;)\s*min-height\s*:\s*0(?:px)?\s*(?:;|$)/i.test(decls)) {
      violations.push(
        `family.css (max-width: 600px): ${selector} must declare min-height: 0 so coarse-pointer .btn/.seg min-height never bloats it`
      );
    }
    const heightMatch = /(?:^|;)\s*height\s*:\s*(\d+)px/i.exec(decls);
    if (!heightMatch || Number(heightMatch[1]) > maxVisualHeight) {
      violations.push(
        `family.css (max-width: 600px): ${selector} visual height must stay <= ${maxVisualHeight}px`
      );
    }
  }

  assert.deepEqual(violations, [], `Touch target violations:\n${violations.join('\n')}`);
});

test('toast styling uses a clean semantic rim with no crescent left stripe', () => {
  for (const [name, text] of [
    ['admin.css', stripComments(readFileSync(join(adminDir, 'admin.css'), 'utf8'))],
    ['family.css', stripComments(readFileSync(join(familyDir, 'family.css'), 'utf8'))],
  ]) {
    assert.ok(
      !/#toast\.(?:ok|error)\s*\{[^}]*inset\s+3px\s+0\s+0/i.test(text),
      `${name} must not draw a crescent left stripe on rounded #toast`,
    );
  }
});
