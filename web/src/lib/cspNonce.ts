/**
 * Reads the runtime CSP nonce from the first `<script nonce="...">` tag in the
 * document. Browsers strip the `nonce` attribute value from the DOM attribute
 * after parsing, while keeping it on the `.nonce` IDL property.
 */
export function readPageCspNonce(): string | null {
  if (typeof document === 'undefined') return null;
  const script = document.querySelector<HTMLScriptElement>('script[nonce]');
  if (!script) return null;
  const nonce = script.nonce || script.getAttribute('nonce') || '';
  return nonce.length > 0 ? nonce : null;
}

let styleNoncePatchInstalled = false;

/**
 * Installs a one-time wrapper around `document.createElement` so dynamically
 * created `<style>` elements (such as xterm.js DOM renderer stylesheets)
 * inherit the page's CSP nonce. Other tag names are returned untouched.
 */
export function installStyleNoncePatch(): void {
  if (styleNoncePatchInstalled || typeof document === 'undefined') return;
  styleNoncePatchInstalled = true;

  const nonce = readPageCspNonce();
  if (!nonce) return;

  const origCreateElement = document.createElement.bind(document);
  document.createElement = function patchedCreateElement(
    tagName: string,
    options?: ElementCreationOptions,
  ): HTMLElement {
    const el =
      options !== undefined
        ? origCreateElement(tagName, options)
        : origCreateElement(tagName);
    if (tagName.toLowerCase() === 'style' && !el.nonce) {
      el.nonce = nonce;
    }
    return el;
  } as typeof document.createElement;
}
