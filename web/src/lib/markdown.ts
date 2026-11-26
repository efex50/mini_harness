import { Marked } from 'marked';
import DOMPurify from 'dompurify';

const marked = new Marked({
  gfm: true,
  breaks: true,
  async: false,
});

DOMPurify.addHook('afterSanitizeAttributes', (node) => {
  if (node.tagName === 'A') {
    node.setAttribute('target', '_blank');
    node.setAttribute('rel', 'noopener noreferrer');
  }
});

const SANITIZE_CONFIG = {
  FORBID_TAGS: ['style', 'form', 'input', 'textarea', 'select', 'script', 'iframe'],
  FORBID_ATTR: ['style'],
};

/**
 * Renders untrusted Markdown into sanitized HTML with safe external links
 * and CSP-safe copy buttons on fenced <pre><code> blocks.
 */
export function renderMarkdown(source: string): string {
  if (!source) return '';
  const parsed = marked.parse(source, { async: false });
  const html = typeof parsed === 'string' ? parsed : '';
  const clean = DOMPurify.sanitize(html, SANITIZE_CONFIG);

  if (typeof document === 'undefined') {
    return clean;
  }

  const tpl = document.createElement('template');
  tpl.innerHTML = clean;

  const pres = tpl.content.querySelectorAll('pre');
  for (const pre of pres) {
    const code = pre.querySelector('code');
    let lang = 'text';
    if (code) {
      for (const cls of code.classList) {
        if (cls.startsWith('language-') && cls.length > 9) {
          lang = cls.slice(9);
          break;
        }
      }
    }

    const wrapper = document.createElement('div');
    wrapper.className = 'md-code-block';

    const header = document.createElement('div');
    header.className = 'md-code-header';

    const langSpan = document.createElement('span');
    langSpan.className = 'md-code-lang';
    langSpan.textContent = lang;

    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'md-code-copy';
    btn.textContent = 'Copy';

    header.appendChild(langSpan);
    header.appendChild(btn);

    pre.replaceWith(wrapper);
    wrapper.appendChild(header);
    wrapper.appendChild(pre);
  }

  return tpl.innerHTML;
}
