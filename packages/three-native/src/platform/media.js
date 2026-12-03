// Media queries over a window of `width` by `height` CSS pixels at device pixel ratio `ratio`, with Edge's answers
// for a desktop with a mouse, a light color scheme and no reduced motion. Features take the plain, min-/max- and
// range forms.
const UNITS = { px: 1, em: 16, rem: 16, dppx: 1, x: 1, dpi: 1 / 96, dpcm: 2.54 / 96 };
function measure(value) {
  const ratio = /^(\d+(?:\.\d+)?)\s*\/\s*(\d+(?:\.\d+)?)$/.exec(value);
  if (ratio) return Number(ratio[1]) / Number(ratio[2]);
  const match = /^(-?\d*\.?\d+)([a-z]*)$/.exec(value);
  return match ? Number(match[1]) * (UNITS[match[2]] ?? 1) : Number.NaN;
}
const compare = (a, operator, b) => ({ '<': a < b, '<=': a <= b, '>': a > b, '>=': a >= b, '=': a === b })[operator];
function feature(name, value, env, log) {
  const ranged = { width: env.width, height: env.height, 'aspect-ratio': env.width / env.height, resolution: env.ratio, 'device-pixel-ratio': env.ratio, '-webkit-device-pixel-ratio': env.ratio };
  const prefix = /^(?:-webkit-)?(min|max)-/.exec(name);
  const base = prefix ? name.slice(prefix[0].length).replace(/^device-pixel-ratio$/, 'device-pixel-ratio') : name;
  if (base in ranged) {
    if (value === undefined) return true;
    const wanted = measure(value);
    return prefix ? compare(ranged[base], prefix[1] === 'min' ? '>=' : '<=', wanted) : ranged[base] === wanted;
  }
  const discrete = {
    orientation: ['landscape', 'portrait'][env.height > env.width ? 1 : 0], color: '8', hover: 'hover', 'any-hover': 'hover',
    pointer: 'fine', 'any-pointer': 'fine', 'prefers-color-scheme': 'light', 'display-mode': 'browser', scan: 'progressive',
  };
  const none = ['prefers-reduced-motion', 'prefers-reduced-transparency', 'prefers-contrast', 'monochrome', 'inverted-colors', 'forced-colors', 'grid', 'prefers-reduced-data'];
  if (name in discrete) return value === undefined || value === discrete[name] || (name === 'color' && measure(value) <= 8);
  if (none.includes(name)) return value === undefined ? false : ['no-preference', 'none', '0'].includes(value);
  if (prefix && (base === 'color' || base === 'monochrome')) return compare(base === 'color' ? 8 : 0, prefix[1] === 'min' ? '>=' : '<=', measure(value));
  log?.(`matchMedia: the ${name} feature is not implemented and does not match`);
  return false;
}
function condition(text, env, log) {
  const plain = /^\(\s*([\w-]+)\s*(?::\s*([^)]+?))?\s*\)$/.exec(text);
  if (plain) return feature(plain[1], plain[2], env, log);
  const range = /^\(\s*(?:([^<>=\s]+)\s*(<=|<|>=|>|=)\s*)?([\w-]+)\s*(?:(<=|<|>=|>|=)\s*([^<>=\s)]+))?\s*\)$/.exec(text);
  if (range) {
    const ranged = { width: env.width, height: env.height, 'aspect-ratio': env.width / env.height, resolution: env.ratio };
    if (!(range[3] in ranged) && range[1] in ranged && !range[4]) return compare(ranged[range[1]], range[2], measure(range[3]));
    const actual = ranged[range[3]];
    if (actual === undefined) return false;
    const flip = { '<': '>', '<=': '>=', '>': '<', '>=': '<=', '=': '=' };
    return (!range[1] || compare(actual, flip[range[2]], measure(range[1]))) && (!range[4] || compare(actual, range[4], measure(range[5])));
  }
  if (text.startsWith('(') && text.endsWith(')')) return evaluateCondition(text.slice(1, -1).trim(), env, log);
  return ['all', 'screen'].includes(text);
}

function evaluateCondition(text, env, log) {
  const negate = text.startsWith('not ');
  if (negate) text = text.slice(4);
  text = text.replace(/^only\s+/, '');
  const terms = [];
  let operator, depth = 0, start = 0;
  for (const match of text.matchAll(/[()]|\s+(and|or)\s+/g)) {
    const [token, next] = match;
    if (token === '(') depth++;
    else if (token === ')') {
      if (--depth < 0) return false;
    } else if (depth === 0) {
      if (operator && operator !== next) return false;
      operator = next;
      terms.push(text.slice(start, match.index).trim());
      start = match.index + token.length;
    }
  }
  terms.push(text.slice(start).trim());
  if (depth !== 0 || terms.some(term => !term || (operator === 'or' && !term.startsWith('(')))) return false;
  const matches = term => condition(term, env, log);
  const result = operator === 'or' ? terms.some(matches) : terms.every(matches);
  return negate ? !result : result;
}
// A media query list's text as Edge serializes it: lowercase, single spaces, `: ` after a feature name, spaces around
// a ratio's slash and around range operators, and `, ` between queries. Text that is not a media query stays as it is.
export function serializeMedia(query) {
  const text = String(query);
  if (!/^[\w\s(),:<>=./+-]*$/.test(text) || /\(\(|\)\(/.test(text) || (text.match(/\(/g) ?? []).length !== (text.match(/\)/g) ?? []).length) return text;
  return text
    .split(',')
    .map(part => part.trim().toLowerCase()
      .replace(/\s+/g, ' ')
      .replace(/\(\s*/g, '(').replace(/\s*\)/g, ')')
      .replace(/\s*:\s*/g, ': ')
      .replace(/\s*(<=|>=|<|>|=)\s*/g, ' $1 ')
      .replace(/(\d)\s*\/\s*(\d)/g, '$1 / $2'))
    .join(', ');
}

export function evaluateMedia(query, env, log) {
  return String(query).split(',').some(part => evaluateCondition(part.trim().toLowerCase(), env, log));
}
