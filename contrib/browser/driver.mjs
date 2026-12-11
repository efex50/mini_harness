import net from 'node:net';
import readline from 'node:readline';
import { chromium } from 'playwright';

const PROTO_VERSION = 1;
const EGRESS_SOCK = process.env.EGRESS_SOCK || '/run/egress/egress.sock';
const PROXY_HOST = '127.0.0.1';
const PROXY_PORT = Number(process.env.PROXY_PORT || 3128);
const VIEWPORT = { width: 1280, height: 720 };
const NAV_TIMEOUT_MS = 25000;
const ACTION_TIMEOUT_MS = 10000;
const MAX_URL_LEN = 8192;
const MAX_TYPE_CHARS = 2000;
const MAX_DOM_CHARS = 20000;
const DEFAULT_DOM_CHARS = 12000;
const MAX_SCROLL_DELTA = 5000;
const MAX_FULLPAGE_HEIGHT = 4096;
const MAX_CLIP_SECONDS = 10;
const MAX_CLIP_FPS = 2;
const MAX_CLIP_FRAMES = 12;
const MAX_TITLE_CHARS = 500;
// The host refuses images above 1 MiB and reply lines above 8 MiB (base64 included).
const MAX_IMAGE_BYTES = 1024 * 1024;
const MAX_REPLY_IMAGE_BYTES = 5 * 1024 * 1024;
const JPEG_QUALITIES = [75, 55, 35, 20];

function logErr(msg) {
  process.stderr.write(`[driver] ${msg}\n`);
}

// Keep stdout strictly reserved for single-line NDJSON protocol messages.
console.log = (...args) => logErr(args.map(String).join(' '));
console.info = (...args) => logErr(args.map(String).join(' '));
console.debug = (...args) => logErr(args.map(String).join(' '));
console.warn = (...args) => logErr(args.map(String).join(' '));
console.error = (...args) => logErr(args.map(String).join(' '));

function emit(obj) {
  process.stdout.write(`${JSON.stringify(obj)}\n`);
}

class DriverError extends Error {
  constructor(code, message, extra = {}) {
    super(message);
    this.code = code;
    this.extra = extra;
  }
}

function startUdsProxy() {
  return new Promise((resolve, reject) => {
    const activeSockets = new Set();
    const server = net.createServer((client) => {
      client.setNoDelay(true);
      const upstream = net.createConnection({ path: EGRESS_SOCK });
      activeSockets.add(client);
      activeSockets.add(upstream);

      const cleanup = () => {
        activeSockets.delete(client);
        activeSockets.delete(upstream);
        if (!client.destroyed) client.destroy();
        if (!upstream.destroyed) upstream.destroy();
      };

      client.on('error', (err) => {
        logErr(`proxy client error: ${err.message}`);
        cleanup();
      });
      upstream.on('error', (err) => {
        logErr(`proxy upstream error: ${err.message}`);
        cleanup();
      });
      client.on('close', () => {
        activeSockets.delete(client);
        if (!upstream.destroyed) upstream.end();
      });
      upstream.on('close', () => {
        activeSockets.delete(upstream);
        if (!client.destroyed) client.end();
      });

      client.pipe(upstream);
      upstream.pipe(client);
    });

    server.once('error', reject);
    server.listen(PROXY_PORT, PROXY_HOST, () => {
      server.removeListener('error', reject);
      server.on('error', (err) => logErr(`proxy server error: ${err.message}`));
      resolve({
        close: () =>
          new Promise((res) => {
            for (const sock of activeSockets) {
              if (!sock.destroyed) sock.destroy();
            }
            activeSockets.clear();
            server.close(() => res());
          }),
      });
    });
  });
}

// Known challenge widgets and interstitials, including Cloudflare Turnstile.
function challengeVendorForUrl(raw) {
  let url;
  try {
    url = new URL(raw);
  } catch {
    return null;
  }
  const host = url.hostname.toLowerCase();
  const under = (domain) => host === domain || host.endsWith(`.${domain}`);
  if (under('challenges.cloudflare.com')) return 'cloudflare';
  if (
    (under('google.com') || under('recaptcha.net')) &&
    url.pathname.toLowerCase().startsWith('/recaptcha')
  ) {
    return 'recaptcha';
  }
  if (under('hcaptcha.com')) return 'hcaptcha';
  if (under('arkoselabs.com') || under('funcaptcha.com')) return 'arkose';
  return null;
}

// A JPEG of at most maxBytes, or null when even the lowest quality is too large.
async function captureJpeg(page, options, maxBytes) {
  for (const quality of JPEG_QUALITIES) {
    const buf = await page.screenshot({ ...options, type: 'jpeg', quality });
    if (buf.length <= maxBytes) return buf;
  }
  return null;
}

function jpegImage(buf) {
  return { mime: 'image/jpeg', data: buf.toString('base64') };
}

async function detectChallenge(page) {
  // Covers the page itself and every (possibly cross-origin) frame.
  for (const frameUrl of page.frames().map((frame) => frame.url())) {
    const vendor = challengeVendorForUrl(frameUrl);
    if (vendor) return { vendor };
  }

  const info = await page
    .evaluate(() => {
      const title = (document.title || '').toLowerCase();
      const text = (document.body?.innerText || '').slice(0, 8000).toLowerCase();
      const srcs = Array.from(document.querySelectorAll('iframe[src], script[src]')).map((el) =>
        (el.getAttribute('src') || '').toLowerCase()
      );
      const hasCfEl = Boolean(
        document.querySelector('.cf-turnstile, #challenge-running, #challenge-form, #cf-challenge-running')
      );
      const hasRecaptchaEl = Boolean(
        document.querySelector('.g-recaptcha, #g-recaptcha, [class*="recaptcha"][data-sitekey]')
      );
      const hasHcaptchaEl = Boolean(
        document.querySelector('.h-captcha, [data-hcaptcha-widget-id]')
      );
      return { title, text, srcs, hasCfEl, hasRecaptchaEl, hasHcaptchaEl };
    })
    .catch(() => null);

  if (!info) return null;

  if (
    info.hasCfEl ||
    info.title.includes('just a moment') ||
    info.text.includes('just a moment') ||
    info.srcs.some((s) => s.includes('challenges.cloudflare.com'))
  ) {
    return { vendor: 'cloudflare' };
  }
  if (info.hasRecaptchaEl || info.srcs.some((s) => s.includes('recaptcha'))) {
    return { vendor: 'recaptcha' };
  }
  if (info.hasHcaptchaEl || info.srcs.some((s) => s.includes('hcaptcha'))) {
    return { vendor: 'hcaptcha' };
  }
  if (info.title.includes('verify you are human') || info.text.includes('verify you are human')) {
    return { vendor: 'anti_bot' };
  }
  return null;
}

function validateHttpUrl(raw) {
  if (typeof raw !== 'string' || raw.length === 0 || raw.length > MAX_URL_LEN) {
    throw new DriverError('invalid_url', 'URL must be a non-empty string within length limit');
  }
  let parsed;
  try {
    parsed = new URL(raw);
  } catch {
    throw new DriverError('invalid_url', 'Malformed URL');
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    throw new DriverError(
      'invalid_url',
      `Refused URL scheme "${parsed.protocol}"; only http: and https: are allowed`
    );
  }
  if (!parsed.hostname) {
    throw new DriverError('invalid_url', 'URL missing hostname');
  }
  return parsed.toString();
}

function clamp(n, min, max) {
  return Math.max(min, Math.min(max, n));
}

function validateRef(ref) {
  if (typeof ref !== 'string' || !/^e\d+$/.test(ref)) {
    throw new DriverError('invalid_params', 'Element ref must match e<number>');
  }
  return ref;
}

async function main() {
  const proxy = await startUdsProxy();
  const browser = await chromium.launch({
    headless: true,
    args: [
      `--proxy-server=http://${PROXY_HOST}:${PROXY_PORT}`,
      '--proxy-bypass-list=<-loopback>',
      '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
      '--disable-quic',
      '--force-webrtc-ip-handling-policy=disable_non_proxied_udp',
      '--disable-background-networking',
      '--disable-sync',
      '--disable-extensions',
      '--disable-component-update',
      '--no-first-run',
      '--no-sandbox',
      '--disable-dev-shm-usage',
    ],
  });

  const context = await browser.newContext({
    acceptDownloads: false,
    permissions: [],
    serviceWorkers: 'block',
    viewport: VIEWPORT,
  });
  context.setDefaultTimeout(ACTION_TIMEOUT_MS);
  context.setDefaultNavigationTimeout(NAV_TIMEOUT_MS);

  const page = await context.newPage();
  page.on('dialog', (dialog) => dialog.dismiss().catch(() => {}));

  let challengeLocked = false;
  let challengeVendor = null;
  let closed = false;

  async function shutdown() {
    if (closed) return;
    closed = true;
    await context.close().catch(() => {});
    await browser.close().catch(() => {});
    await proxy.close().catch(() => {});
  }

  // Locks interaction when the current page is a challenge.
  async function observeChallenge() {
    const challenge = await detectChallenge(page);
    if (challenge) {
      challengeLocked = true;
      challengeVendor = challenge.vendor;
    }
    return challenge;
  }

  async function assertNoChallenge() {
    const challenge = await observeChallenge();
    if (challenge) {
      throw new DriverError(
        'challenge_detected',
        `CAPTCHA or anti-bot challenge detected (${challenge.vendor})`,
        { vendor: challenge.vendor }
      );
    }
  }

  async function assertNoChallengeBefore() {
    if (challengeLocked) {
      throw new DriverError(
        'challenge_locked',
        'Interaction refused while anti-bot challenge is active',
        { vendor: challengeVendor }
      );
    }
    await assertNoChallenge();
  }

  // The one result shape of every method.
  async function pageResult({ dom = '', images = [] } = {}) {
    const title = await page.title().catch(() => '');
    return {
      url: page.url().slice(0, MAX_URL_LEN),
      title: title.slice(0, MAX_TITLE_CHARS),
      challenge: challengeLocked ? challengeVendor : null,
      dom,
      images,
    };
  }

  async function handleCommand(method, params) {
    switch (method) {
      case 'open': {
        const url = validateHttpUrl(params?.url);
        await page.goto(url, { waitUntil: 'domcontentloaded', timeout: NAV_TIMEOUT_MS });
        await page.waitForLoadState('load', { timeout: 2000 }).catch(() => {});
        challengeLocked = false;
        await assertNoChallenge();
        return pageResult();
      }

      case 'click': {
        await assertNoChallengeBefore();
        if (params?.ref !== undefined && params?.ref !== null) {
          const ref = validateRef(params.ref);
          const loc = page.locator(`[data-mh-ref="${ref}"]`).first();
          if ((await loc.count()) === 0) {
            throw new DriverError('element_not_found', `No element found for ref ${ref}`);
          }
          await loc.click({ timeout: ACTION_TIMEOUT_MS });
        } else if (
          typeof params?.x === 'number' &&
          typeof params?.y === 'number' &&
          Number.isFinite(params.x) &&
          Number.isFinite(params.y) &&
          params.x >= 0 &&
          params.y >= 0 &&
          params.x <= 10000 &&
          params.y <= 10000
        ) {
          await page.mouse.click(params.x, params.y);
        } else {
          throw new DriverError('invalid_params', 'click requires ref or finite {x, y}');
        }
        await page.waitForLoadState('domcontentloaded', { timeout: 2000 }).catch(() => {});
        await page.waitForTimeout(150);
        await assertNoChallenge();
        return pageResult();
      }

      case 'type': {
        await assertNoChallengeBefore();
        if (typeof params?.text !== 'string') {
          throw new DriverError('invalid_params', 'type requires string text');
        }
        if (params.text.length > MAX_TYPE_CHARS) {
          throw new DriverError(
            'invalid_params',
            `text exceeds maximum length of ${MAX_TYPE_CHARS} chars`
          );
        }

        if (params?.ref !== undefined && params?.ref !== null) {
          const ref = validateRef(params.ref);
          const loc = page.locator(`[data-mh-ref="${ref}"]`).first();
          if ((await loc.count()) === 0) {
            throw new DriverError('element_not_found', `No element found for ref ${ref}`);
          }
          const isPassword = await loc.evaluate(
            (el) => el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'password'
          );
          if (isPassword) {
            throw new DriverError('password_refused', 'Refusing to type into password input');
          }
          await loc.click({ timeout: ACTION_TIMEOUT_MS });
          if (params.clear) {
            await loc.fill('', { timeout: 5000 }).catch(() => {});
          }
          await page.keyboard.type(params.text);
        } else {
          const activeIsPassword = await page.evaluate(() => {
            const el = document.activeElement;
            return Boolean(
              el && el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'password'
            );
          });
          if (activeIsPassword) {
            throw new DriverError('password_refused', 'Refusing to type into password input');
          }
          await page.keyboard.type(params.text);
        }

        if (params?.submit) {
          await page.keyboard.press('Enter');
          await page.waitForLoadState('domcontentloaded', { timeout: 2000 }).catch(() => {});
          await page.waitForTimeout(200);
        }
        await assertNoChallenge();
        return pageResult();
      }

      case 'scroll': {
        const rawDy = params?.dy ?? 0;
        const rawDx = params?.dx ?? 0;
        if (
          typeof rawDy !== 'number' ||
          !Number.isFinite(rawDy) ||
          typeof rawDx !== 'number' ||
          !Number.isFinite(rawDx)
        ) {
          throw new DriverError('invalid_params', 'scroll dx/dy must be finite numbers');
        }
        const dy = clamp(rawDy, -MAX_SCROLL_DELTA, MAX_SCROLL_DELTA);
        const dx = clamp(rawDx, -MAX_SCROLL_DELTA, MAX_SCROLL_DELTA);
        await page.evaluate(([x, y]) => window.scrollBy(x, y), [dx, dy]);
        await page.waitForTimeout(150);
        await observeChallenge();
        return pageResult();
      }

      case 'back': {
        await page.goBack({ waitUntil: 'domcontentloaded', timeout: NAV_TIMEOUT_MS }).catch(() => null);
        // Re-evaluated below: if we are still on a challenge it locks again.
        challengeLocked = false;
        await assertNoChallenge();
        return pageResult();
      }

      case 'screenshot': {
        const fullPage = Boolean(params?.full_page);
        let buf = null;
        if (fullPage) {
          const scrollHeight = await page
            .evaluate(() => Math.max(document.documentElement.scrollHeight || 0, window.innerHeight))
            .catch(() => VIEWPORT.height);
          if (scrollHeight <= MAX_FULLPAGE_HEIGHT) {
            buf = await captureJpeg(page, { fullPage: true }, MAX_IMAGE_BYTES);
          } else {
            await page.setViewportSize({ width: VIEWPORT.width, height: MAX_FULLPAGE_HEIGHT });
            try {
              buf = await captureJpeg(page, { fullPage: false }, MAX_IMAGE_BYTES);
            } finally {
              await page.setViewportSize(VIEWPORT).catch(() => {});
            }
          }
        }
        // Also the fallback for a full page that does not fit at any quality.
        buf ??= await captureJpeg(page, { fullPage: false }, MAX_IMAGE_BYTES);
        await observeChallenge();
        return pageResult({ images: buf ? [jpegImage(buf)] : [] });
      }

      case 'record_clip': {
        const rawSec = params?.seconds ?? 4;
        const rawFps = params?.fps ?? 2;
        if (
          typeof rawSec !== 'number' ||
          !Number.isFinite(rawSec) ||
          rawSec <= 0 ||
          typeof rawFps !== 'number' ||
          !Number.isFinite(rawFps) ||
          rawFps <= 0
        ) {
          throw new DriverError('invalid_params', 'record_clip seconds and fps must be positive');
        }
        const seconds = Math.min(rawSec, MAX_CLIP_SECONDS);
        const fps = Math.min(rawFps, MAX_CLIP_FPS);
        const totalFrames = clamp(Math.floor(seconds * fps), 1, MAX_CLIP_FRAMES);
        const intervalMs = Math.round(1000 / fps);

        const maxFrameBytes = Math.min(
          MAX_IMAGE_BYTES,
          Math.floor(MAX_REPLY_IMAGE_BYTES / totalFrames)
        );
        const images = [];
        for (let i = 0; i < totalFrames; i++) {
          const frameStart = Date.now();
          const buf = await captureJpeg(page, { fullPage: false }, maxFrameBytes);
          if (buf) images.push(jpegImage(buf));
          if (i < totalFrames - 1) {
            const delay = intervalMs - (Date.now() - frameStart);
            if (delay > 0) {
              await page.waitForTimeout(delay);
            }
          }
        }
        await observeChallenge();
        return pageResult({ images });
      }

      case 'dom': {
        const rawMax = params?.max_chars ?? DEFAULT_DOM_CHARS;
        if (typeof rawMax !== 'number' || !Number.isFinite(rawMax) || rawMax <= 0) {
          throw new DriverError('invalid_params', 'max_chars must be a positive number');
        }
        const maxChars = clamp(Math.floor(rawMax), 200, MAX_DOM_CHARS);

        const snap = await page.evaluate((limit) => {
          document.querySelectorAll('[data-mh-ref]').forEach((el) => el.removeAttribute('data-mh-ref'));

          const clean = (s) => (s || '').replace(/\s+/g, ' ').trim();
          const isVisible = (el) => {
            if (!el || el.nodeType !== 1) return false;
            const style = window.getComputedStyle(el);
            if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') {
              return false;
            }
            const rect = el.getBoundingClientRect();
            return rect.width > 0 && rect.height > 0;
          };

          const selector = [
            'a[href]',
            'button',
            'input',
            'textarea',
            'select',
            '[role="button"]',
            '[role="link"]',
            '[role="textbox"]',
            '[role="checkbox"]',
            '[role="radio"]',
            '[role="tab"]',
            '[role="menuitem"]',
            '[tabindex]:not([tabindex="-1"])',
            'summary',
          ].join(',');

          const interactiveLines = [];
          const candidates = Array.from(document.querySelectorAll(selector));
          let refIndex = 0;
          for (const el of candidates) {
            if (refIndex >= 200) break;
            if (!isVisible(el)) continue;
            refIndex += 1;
            const ref = `e${refIndex}`;
            el.setAttribute('data-mh-ref', ref);

            const tag = el.tagName.toLowerCase();
            const attrs = [];
            if (tag === 'input') {
              const type = (el.getAttribute('type') || 'text').toLowerCase();
              attrs.push(`type=${type}`);
              const placeholder = clean(el.getAttribute('placeholder'));
              if (placeholder) attrs.push(`placeholder="${placeholder.slice(0, 60)}"`);
              if (type === 'password') {
                attrs.push('value=[REDACTED]');
              } else if (el.value) {
                attrs.push(`value="${clean(el.value).slice(0, 60)}"`);
              }
            } else if (tag === 'a') {
              const href = clean(el.getAttribute('href'));
              if (href) attrs.push(`href="${href.slice(0, 80)}"`);
            } else if (tag === 'textarea' && el.value) {
              attrs.push(`value="${clean(el.value).slice(0, 60)}"`);
            }

            const role = clean(el.getAttribute('role'));
            if (role && tag !== role) attrs.push(`role=${role}`);
            const label = clean(
              el.getAttribute('aria-label') || el.innerText || el.textContent || el.getAttribute('title')
            ).slice(0, 100);

            const attrStr = attrs.length ? ` ${attrs.join(' ')}` : '';
            const labelStr = label ? ` "${label}"` : '';
            interactiveLines.push(`[${ref}] <${tag}${attrStr}>${labelStr}`);
          }

          const rawText = clean(document.body?.innerText || '');
          const header = `URL: ${location.href.slice(0, 2048)}\nTitle: ${clean(document.title).slice(0, 500)}\n`;
          const elemBlock = interactiveLines.length
            ? `\nInteractive elements:\n${interactiveLines.join('\n')}\n`
            : '\nInteractive elements: (none)\n';

          let combined = header + elemBlock;
          if (combined.length < limit - 32 && rawText) {
            const remaining = limit - combined.length - 13;
            const textSlice = rawText.slice(0, Math.max(0, remaining));
            combined += `\nPage text:\n${textSlice}`;
          }

          return { text: combined.slice(0, limit) };
        }, maxChars);

        await observeChallenge();
        return pageResult({ dom: snap.text });
      }

      default:
        throw new DriverError('unknown_method', `Unsupported method "${method}"`);
    }
  }

  emit({ event: 'ready', proto: PROTO_VERSION, chromium: browser.version() });

  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  let queue = Promise.resolve();

  rl.on('line', (line) => {
    const trimmed = line.trim();
    if (!trimmed) return;

    queue = queue.then(async () => {
      let req;
      try {
        req = JSON.parse(trimmed);
      } catch (err) {
        emit({
          id: null,
          ok: false,
          error: { code: 'invalid_json', message: err.message },
        });
        return;
      }

      const id = req?.id ?? null;
      const method = req?.method;
      if (typeof method !== 'string' || !method) {
        emit({
          id,
          ok: false,
          error: { code: 'invalid_request', message: 'Request must include string method' },
        });
        return;
      }

      if (method === 'close') {
        await shutdown();
        emit({
          id,
          ok: true,
          result: { url: '', title: '', challenge: null, dom: '', images: [] },
        });
        process.exit(0);
      }

      try {
        const result = await handleCommand(method, req?.params ?? {});
        emit({ id, ok: true, result });
      } catch (err) {
        if (err instanceof DriverError) {
          emit({
            id,
            ok: false,
            error: { code: err.code, message: err.message, ...err.extra },
          });
        } else {
          emit({
            id,
            ok: false,
            error: { code: 'driver_error', message: err?.message || String(err) },
          });
        }
      }
    });
  });

  rl.on('close', () => {
    queue = queue.then(async () => {
      await shutdown();
      process.exit(0);
    });
  });

  const onSignal = () => {
    shutdown().finally(() => process.exit(0));
  };
  process.on('SIGINT', onSignal);
  process.on('SIGTERM', onSignal);
  process.on('uncaughtException', (err) => {
    logErr(`uncaughtException: ${err?.stack || err}`);
  });
  process.on('unhandledRejection', (err) => {
    logErr(`unhandledRejection: ${err?.stack || err}`);
  });
}

main().catch((err) => {
  logErr(`fatal startup error: ${err?.stack || err}`);
  process.exit(1);
});
