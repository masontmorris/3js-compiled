export function* cssDelimiters(text, delimiters) {
  let quote = '', parentheses = 0, brackets = 0;
  for (let i = 0; i < text.length; i++) {
    const char = text[i];
    if (char === '\\') i++;
    else if (quote) { if (char === quote) quote = ''; }
    else if (char === '"' || char === "'") quote = char;
    else if (char === '(') parentheses++;
    else if (char === ')' && parentheses) parentheses--;
    else if (char === '[') brackets++;
    else if (char === ']' && brackets) brackets--;
    else if (!parentheses && !brackets && delimiters.test(char)) yield i;
  }
}

export function splitCssList(text, delimiter) {
  let start = 0;
  const parts = [];
  for (const end of cssDelimiters(text, delimiter)) {
    if (end > start) parts.push(text.slice(start, end).trim());
    start = end + 1;
  }
  if (start < text.length) parts.push(text.slice(start).trim());
  return parts;
}
