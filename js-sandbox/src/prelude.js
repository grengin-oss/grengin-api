// Web-platform shims for the sandbox. Evaluated once before the model's code; `host` holds the
// native functions and never becomes a global. Returns the virtual-timer runner.
(function (host) {
  'use strict';
  const g = globalThis;

  // A lone surrogate, such as half of a cut emoji, can't cross into UTF-8; browsers replace it too.
  const text = (value) => String(value).toWellFormed();
  const utf8Encode = (value) => host.utf8Encode(text(value));

  const show = (v) => {
    if (typeof v === 'string') return v;
    if (v instanceof Error) return v.stack ? `${v.name}: ${v.message}\n${v.stack}` : String(v);
    try {
      const json = JSON.stringify(v);
      return json === undefined ? String(v) : json;
    } catch {
      return String(v);
    }
  };
  const logger = (level) => (...args) => host.log(level, text(args.map(show).join(' ')));
  g.console = Object.freeze({
    log: logger('log'),
    info: logger('info'),
    warn: logger('warn'),
    error: logger('error'),
    debug: logger('debug'),
    trace: logger('debug'),
  });

  const asBytes = (data) => {
    if (data instanceof Uint8Array) return data;
    if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    if (data instanceof ArrayBuffer) return new Uint8Array(data);
    return null;
  };

  class TextEncoder {
    get encoding() {
      return 'utf-8';
    }
    encode(input = '') {
      return utf8Encode(input);
    }
    encodeInto(input, dest) {
      let read = 0;
      let written = 0;
      for (const char of text(input)) {
        const bytes = utf8Encode(char);
        if (written + bytes.length > dest.length) break;
        dest.set(bytes, written);
        read += char.length;
        written += bytes.length;
      }
      return { read, written };
    }
  }

  // WHATWG maps ascii/latin1 labels to windows-1252, which differs from latin1 only in 0x80-0x9f.
  const CP1252 = [0x20ac, 0x81, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160,
    0x2039, 0x152, 0x8d, 0x17d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014,
    0x2dc, 0x2122, 0x161, 0x203a, 0x153, 0x9d, 0x17e, 0x178];
  const ENCODINGS = {
    'utf-8': 'utf-8', utf8: 'utf-8', 'unicode-1-1-utf-8': 'utf-8',
    ascii: 'windows-1252', 'us-ascii': 'windows-1252', latin1: 'windows-1252',
    'iso-8859-1': 'windows-1252', 'windows-1252': 'windows-1252', cp1252: 'windows-1252',
    'utf-16le': 'utf-16le', 'utf-16': 'utf-16le',
  };
  const decodeChunks = (bytes, charAt) => {
    let out = '';
    for (let i = 0; i < bytes.length; i += 8192) {
      out += String.fromCharCode.apply(null, Array.from(bytes.subarray(i, i + 8192), charAt));
    }
    return out;
  };
  class TextDecoder {
    constructor(label = 'utf-8', options = {}) {
      const encoding = ENCODINGS[String(label).trim().toLowerCase()];
      if (!encoding) throw new RangeError(`TextDecoder: unsupported encoding "${label}"`);
      this.encoding = encoding;
      this.ignoreBOM = Boolean(options.ignoreBOM);
    }
    decode(input) {
      if (input === undefined) return '';
      const bytes = asBytes(input);
      if (!bytes) throw new TypeError('TextDecoder.decode expects an ArrayBuffer or a typed array');
      let text;
      if (this.encoding === 'utf-8') text = host.utf8Decode(bytes.slice());
      else if (this.encoding === 'windows-1252') {
        text = decodeChunks(bytes, (b) => (b >= 0x80 && b <= 0x9f ? CP1252[b - 0x80] : b));
      } else {
        const units = new Uint16Array(bytes.length >> 1);
        for (let i = 0; i < units.length; i++) units[i] = bytes[2 * i] | (bytes[2 * i + 1] << 8);
        text = decodeChunks(units, (u) => u);
      }
      return !this.ignoreBOM && text.charCodeAt(0) === 0xfeff ? text.slice(1) : text;
    }
  }
  g.TextEncoder = TextEncoder;
  g.TextDecoder = TextDecoder;

  // The HTML structured clone for plain data: cycles, Date, RegExp, Map, Set, ArrayBuffer and
  // views, Error. Functions and symbols throw, like the real one.
  g.structuredClone = (value) => {
    const seen = new Map();
    const clone = (v) => {
      if (v === null || (typeof v !== 'object' && typeof v !== 'function')) {
        if (typeof v === 'symbol') throw new TypeError('structuredClone: a symbol could not be cloned');
        return v;
      }
      if (typeof v === 'function') throw new TypeError('structuredClone: a function could not be cloned');
      if (seen.has(v)) return seen.get(v);
      let out;
      if (v instanceof Date) out = new Date(v.getTime());
      else if (v instanceof RegExp) out = new RegExp(v.source, v.flags);
      else if (v instanceof ArrayBuffer) out = v.slice(0);
      else if (ArrayBuffer.isView(v)) {
        out = new v.constructor(v.buffer.slice(v.byteOffset, v.byteOffset + v.byteLength));
      } else if (v instanceof Map) {
        out = new Map();
        seen.set(v, out);
        for (const [k, x] of v) out.set(clone(k), clone(x));
        return out;
      } else if (v instanceof Set) {
        out = new Set();
        seen.set(v, out);
        for (const x of v) out.add(clone(x));
        return out;
      } else if (v instanceof Error) {
        out = new v.constructor(v.message);
        if (v.stack) out.stack = v.stack;
      } else {
        out = Array.isArray(v) ? new Array(v.length) : {};
        seen.set(v, out);
        for (const key of Object.keys(v)) out[key] = clone(v[key]);
        return out;
      }
      seen.set(v, out);
      return out;
    };
    return clone(value);
  };

  // Virtual time: callbacks run in due order once the microtask queue is empty, with no real
  // waiting, so library code that defers with setTimeout still finishes.
  let now = 0;
  let nextId = 0;
  const timers = new Map();
  const schedule = (fn, ms, args, repeat) => {
    const id = ++nextId;
    const delay = Math.max(repeat ? 1 : 0, Number.isFinite(Number(ms)) ? Number(ms) : 0);
    timers.set(id, { at: now + delay, fn, args, every: repeat ? delay : 0 });
    return id;
  };
  g.setTimeout = (fn, ms, ...args) => schedule(fn, ms, args, false);
  g.setInterval = (fn, ms, ...args) => schedule(fn, ms, args, true);
  g.setImmediate = (fn, ...args) => schedule(fn, 0, args, false);
  g.clearTimeout = g.clearInterval = g.clearImmediate = (id) => {
    timers.delete(id);
  };
  // Once the module has finished, an interval nobody cleared must not keep the run alive.
  const runTimer = (finished) => {
    let dueId = 0;
    let due = null;
    if (finished && ![...timers.values()].some((timer) => !timer.every)) return false;
    for (const [id, timer] of timers) {
      if (!due || timer.at < due.at) {
        dueId = id;
        due = timer;
      }
    }
    if (!due) return false;
    now = due.at;
    if (due.every) due.at = now + due.every;
    else timers.delete(dueId);
    if (typeof due.fn === 'function') due.fn(...due.args);
    return true;
  };

  g.crypto = Object.freeze({
    getRandomValues(array) {
      const view = ArrayBuffer.isView(array) && !(array instanceof DataView) ? array : null;
      if (!view) throw new TypeError('crypto.getRandomValues expects an integer typed array');
      if (view.byteLength > 65536) throw new RangeError('crypto.getRandomValues: at most 65536 bytes');
      new Uint8Array(view.buffer, view.byteOffset, view.byteLength).set(host.random(view.byteLength));
      return array;
    },
    randomUUID() {
      const b = host.random(16);
      b[6] = (b[6] & 0x0f) | 0x40;
      b[8] = (b[8] & 0x3f) | 0x80;
      const hex = Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
      return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
    },
  });

  const blobBytes = new WeakMap();
  const partBytes = (part) => {
    if (blobBytes.has(part)) return blobBytes.get(part);
    return asBytes(part) || utf8Encode(part);
  };
  class Blob {
    constructor(parts = [], options = {}) {
      const chunks = Array.from(parts, partBytes);
      const out = new Uint8Array(chunks.reduce((n, c) => n + c.length, 0));
      let offset = 0;
      for (const chunk of chunks) {
        out.set(chunk, offset);
        offset += chunk.length;
      }
      blobBytes.set(this, out);
      this.type = String(options.type || '').toLowerCase();
    }
    get size() {
      return blobBytes.get(this).length;
    }
    async arrayBuffer() {
      return blobBytes.get(this).slice().buffer;
    }
    async bytes() {
      return blobBytes.get(this).slice();
    }
    async text() {
      return host.utf8Decode(blobBytes.get(this).slice());
    }
    slice(start = 0, end = this.size, type = '') {
      return new Blob([blobBytes.get(this).slice(start, end)], { type });
    }
  }
  class File extends Blob {
    constructor(parts, name, options = {}) {
      super(parts, options);
      this.name = String(name);
      this.lastModified = options.lastModified ?? Date.now();
    }
  }
  g.Blob = Blob;
  g.File = File;
  g.self = g;

  g.grengin = Object.freeze({
    writeFile(name, data, mime) {
      let bytes;
      let type = mime;
      if (typeof data === 'string') bytes = utf8Encode(data);
      else if (blobBytes.has(data)) {
        bytes = blobBytes.get(data);
        type = type || data.type;
      } else bytes = asBytes(data);
      if (!bytes) {
        throw new TypeError('grengin.writeFile(name, data, mime?): data must be a string, Uint8Array, ArrayBuffer or Blob');
      }
      host.writeFile(text(name), text(type || ''), bytes.slice());
    },
  });

  return runTimer;
})
