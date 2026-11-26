import { fileURLToPath, URL } from 'node:url';
import { defineConfig, type Plugin } from 'vite';
import vue from '@vitejs/plugin-vue';
import { viteSingleFile } from 'vite-plugin-singlefile';

/**
 * Walks top-level <script> and <style> elements in the singlefile HTML bundle
 * and injects `nonce="__CSP_NONCE__"` into every inline tag without touching
 * string literals inside script bodies.
 */
function cspNoncePlaceholder(): Plugin {
  return {
    name: 'csp-nonce-placeholder',
    enforce: 'post',
    generateBundle: {
      order: 'post',
      handler(_options, bundle) {
        const asset = bundle['index.html'];
        if (!asset || asset.type !== 'asset') {
          throw new Error('cspNoncePlaceholder: bundle["index.html"] asset not found');
        }

        const raw =
          typeof asset.source === 'string'
            ? asset.source
            : new TextDecoder().decode(asset.source);

        let out = '';
        let pos = 0;
        let noncedCount = 0;
        const lower = raw.toLowerCase();

        while (pos < raw.length) {
          const nextScript = lower.indexOf('<script', pos);
          const nextStyle = lower.indexOf('<style', pos);

          let tagStart = -1;
          let tagName: 'script' | 'style' | null = null;

          if (nextScript !== -1 && (nextStyle === -1 || nextScript < nextStyle)) {
            tagStart = nextScript;
            tagName = 'script';
          } else if (nextStyle !== -1) {
            tagStart = nextStyle;
            tagName = 'style';
          }

          if (tagStart === -1 || tagName === null) {
            out += raw.slice(pos);
            break;
          }

          // Ensure `<script` or `<style` is a real tag name boundary.
          const afterNameIdx = tagStart + 1 + tagName.length;
          const boundaryChar = raw[afterNameIdx] ?? '';
          if (!/[\s>/]/.test(boundaryChar)) {
            out += raw.slice(pos, afterNameIdx);
            pos = afterNameIdx;
            continue;
          }

          const openTagEnd = raw.indexOf('>', afterNameIdx);
          if (openTagEnd === -1) {
            out += raw.slice(pos);
            break;
          }

          const attrs = raw.slice(afterNameIdx, openTagEnd);
          const isSelfClosing = attrs.trimEnd().endsWith('/');
          const hasSrc = /\bsrc\s*=/i.test(attrs);
          const hasNonce = /\bnonce\s*=/i.test(attrs);

          out += raw.slice(pos, afterNameIdx);

          if (!hasSrc && !isSelfClosing) {
            if (!hasNonce) {
              out += ' nonce="__CSP_NONCE__"';
            }
            noncedCount += 1;
          }

          out += raw.slice(afterNameIdx, openTagEnd + 1);
          pos = openTagEnd + 1;

          if (!isSelfClosing) {
            const closeTag = `</${tagName}>`;
            const closeIdx = lower.indexOf(closeTag, pos);
            if (closeIdx === -1) {
              out += raw.slice(pos);
              pos = raw.length;
              break;
            }
            out += raw.slice(pos, closeIdx + closeTag.length);
            pos = closeIdx + closeTag.length;
          }
        }

        if (noncedCount < 2) {
          throw new Error(
            `cspNoncePlaceholder: expected at least 2 inline <script>/<style> tags, got ${noncedCount}`
          );
        }

        asset.source = out;
      },
    },
  };
}

export default defineConfig({
  plugins: [vue(), viteSingleFile(), cspNoncePlaceholder()],
  resolve: {
    alias: {
      '@': fileURLToPath(new URL('./src', import.meta.url)),
    },
  },
  build: {
    modulePreload: { polyfill: false },
    cssCodeSplit: false,
    assetsInlineLimit: 1e8,
  },
  server: {
    proxy: {
      '/api': 'http://127.0.0.1:7879',
    },
  },
});
