// The key bar for touch screens.
//
// An on-screen keyboard has no Esc, no Tab, and no arrows — the three keys
// pressed most often in a terminal. Without this, a session opened from a phone
// can do little beyond typing and pressing Enter.
//
// The list DELIBERATELY does not copy the bar of a remote-desktop app. Win,
// PrtScr, ScrollLock and Menu mean nothing to a PTY — all they send are keys
// that never reach the shell. What is here instead is what such a bar lacks:
// interrupt, EOF, suspend, history search, and Shift+Tab.

import { touchOnlyDevice } from './touchscroll.js';

const LS = 'sh.keybar';
const LS_VOICE = 'sh.voice.lang';

/// The byte sequence each key sends. All of them are sequences a terminal
/// actually understands, not key names — the daemon passes bytes through as-is.
const ESC = '\x1b';

const ROW1 = [
  { label: 'Esc', seq: ESC, title: 'Escape' },
  // ⇧Tab and ⏎ are the two an agent session presses all day — one cycles input
  // modes, the other submits — so neither may cost two taps. Enter is on the
  // bar at all, despite every phone keyboard having one, because that keyboard
  // is usually down: the terminal is a canvas and not a field, so nothing
  // raises it, and reaching a submit key should not first mean summoning one.
  // It sits after Ctrl, nearer the thumb and away from Esc.
  { label: '⇧Tab', seq: `${ESC}[Z`, title: 'Shift+Tab' },
  { label: 'Ctrl', mod: 'ctrl', title: 'Tap, then press a letter' },
  { label: '⏎', seq: '\r', title: 'Enter' },
  { label: '←', seq: `${ESC}[D`, title: 'Left' },
  { label: '↑', seq: `${ESC}[A`, title: 'Up — previous command' },
  { label: '↓', seq: `${ESC}[B`, title: 'Down' },
  { label: '→', seq: `${ESC}[C`, title: 'Right' },
];

const ROW2 = [
  // Paste has to be a KEY on a phone. The terminal is drawn on a canvas, not an
  // editable field, so a long press raises no paste bubble; and Ctrl+V through
  // this bar would only type the byte 0x16 at the program. The button reads the
  // clipboard through the browser API — which is also why it needs HTTPS (the
  // tunnel) or localhost: on plain LAN http the browser refuses.
  { label: 'Paste', act: 'paste', title: 'Paste the clipboard into the terminal' },
  // Speech, heard by the browser in hand — a phone's microphone, not the one
  // on the machine the agent runs on, which is all an agent's own voice mode
  // can listen to. What was said is typed, not sent: ⏎ stays a decision.
  { label: '🎤', act: 'mic', title: 'Dictate — what you say is typed into the terminal' },
  // The same, heard by Gemini instead of by the browser: slower by a few
  // seconds, but it works in any browser and copes with two languages in one
  // sentence. The recording goes through the daemon to OpenRouter.
  { label: '🎤G', act: 'hear', title: 'Dictate through Gemini — tap, speak, tap again' },
  // Its sibling: on a phone there is no drag-and-drop either. The picker this
  // opens offers files, gallery and camera; the file then rides the same route as a drop —
  // saved on the daemon's machine, its path typed into the terminal.
  { label: 'File', act: 'upload', title: 'Send a file or a photo — its path is typed into the terminal' },
  // A finger cannot hover, so tapping a URL drawn on the canvas is a coin
  // toss — and the long ones agents print are often broken across lines by
  // the program itself. This opens a list of them instead, stitched back
  // together, each row big enough for a thumb.
  { label: '🔗', act: 'links', title: 'Links this terminal has printed' },
  // The terminal is not page text, so a phone cannot select in it. This shows
  // the same lines as page text, where the device's own selection works.
  { label: 'Select', act: 'select', title: 'Select and copy text from this terminal' },
  // Completion is a shell need rather than an agent one: worth a seat, but one
  // that can afford the tap which opens this row. The first row is full at
  // eight keys and the ⋯ — a tenth tips it into scrolling on a 390 px phone,
  // and what scrolls off the end is the arrows.
  { label: 'Tab', seq: '\t', title: 'Complete' },
  { label: '^C', seq: '\x03', title: 'Interrupt' },
  { label: '^D', seq: '\x04', title: 'End of input' },
  { label: '^R', seq: '\x12', title: 'Search history' },
  { label: 'Home', seq: `${ESC}[H` },
  { label: 'End', seq: `${ESC}[F` },
  { label: 'PgUp', seq: `${ESC}[5~` },
  { label: 'PgDn', seq: `${ESC}[6~` },
  { label: 'Del', seq: `${ESC}[3~`, title: 'Delete forward' },
  // Cut on purpose, each for its own reason:
  //  Alt — it armed readline's meta bindings, the rarest need on the bar, and
  //       the seat reads better as Tab;
  //  ^L — redraw-the-screen matters on a teletype, not under an agent that
  //       repaints constantly, and reading back is the scrollback control's job;
  //  ^Z — suspend is a trap here: one stray tap "freezes" the program, and the
  //       cure is typing `fg`, which nothing on the screen suggests.
];

/// Letters that have a control-code counterpart. `a` → 0x01 … `z` → 0x1a, plus
/// a few punctuation marks that are also valid.
/// A recording as the 16 kHz mono WAV a speech model wants, in base64. What
/// the recorder produces differs by browser (WebM here, MP4 there); WAV is
/// the one container every model takes.
async function wav16k(blob) {
  const ctx = new AudioContext();
  const heard = await ctx.decodeAudioData(await blob.arrayBuffer());
  ctx.close();
  const off = new OfflineAudioContext(1, Math.ceil(heard.duration * 16000), 16000);
  const src = off.createBufferSource();
  src.buffer = heard;
  src.connect(off.destination);
  src.start();
  const pcm = (await off.startRendering()).getChannelData(0);
  const v = new DataView(new ArrayBuffer(44 + pcm.length * 2));
  const tag = (at, s) => [...s].forEach((c, i) => v.setUint8(at + i, c.charCodeAt(0)));
  tag(0, 'RIFF');
  v.setUint32(4, 36 + pcm.length * 2, true);
  tag(8, 'WAVEfmt ');
  v.setUint32(16, 16, true);
  v.setUint16(20, 1, true); // PCM
  v.setUint16(22, 1, true); // one channel
  v.setUint32(24, 16000, true);
  v.setUint32(28, 32000, true); // bytes a second
  v.setUint16(32, 2, true);
  v.setUint16(34, 16, true);
  tag(36, 'data');
  v.setUint32(40, pcm.length * 2, true);
  pcm.forEach((x, i) => v.setInt16(44 + i * 2, Math.max(-1, Math.min(1, x)) * 0x7fff, true));
  return new Promise((done, fail) => {
    const r = new FileReader();
    r.onload = () => done(r.result.slice(r.result.indexOf(',') + 1));
    r.onerror = () => fail(r.error);
    r.readAsDataURL(new Blob([v]));
  });
}

function ctrlByte(ch) {
  const c = ch.toUpperCase().charCodeAt(0);
  if (c >= 64 && c <= 95) return String.fromCharCode(c - 64); // @ A..Z [ \ ] ^ _
  if (ch === '?') return '\x7f';
  return null;
}

export class KeyBar {
  /// `send(text)` sends bytes to the terminal currently active.
  /// `onResize()` is called when the bar's height changes, so the PTY is
  /// renegotiated.
  constructor(host, { send, onResize, onPaste, onUpload, onLinks, onSelect, onSay, onHear, onNote }) {
    /// `onHear(wavBase64)` resolves to the words in a recording.
    this.onHear = onHear;
    /// The recording now running for it, and whether its answer is awaited.
    this.tape = null;
    this.waiting = false;
    this.send = send;
    this.onSay = onSay;
    this.onNote = onNote;
    /// The dictation now listening, if one is.
    this.rec = null;
    this.onPaste = onPaste;
    this.onUpload = onUpload;
    this.onLinks = onLinks;
    this.onSelect = onSelect;
    this.onResize = onResize;
    this.ctrl = false;
    this.expanded = false;

    const saved = localStorage.getItem(LS);
    /// null = follow the device; '1'/'0' = a choice made by hand.
    this.forced = saved === null ? null : saved === '1';

    this.el = document.createElement('div');
    this.el.id = 'keybar';
    this.el.hidden = true;
    host.appendChild(this.el);

    // Pressing a key here must not move focus: if focus leaves the terminal, the
    // on-screen keyboard closes itself on every tap.
    this.el.addEventListener('pointerdown', (e) => {
      const b = e.target.closest('button');
      if (!b) return;
      e.preventDefault();
      this.hit(b);
    });

    this.paint();
  }

  /// Whether this bar is any use on this device: wherever the primary pointer
  /// is touch. The shared rule (`touchOnlyDevice`) carries the history of why it
  /// is exactly that and not more — each refinement tried on top of it hid the
  /// bar from a real phone or showed it on a real laptop.
  get applicable() {
    return touchOnlyDevice();
  }

  /// Whether the bar is showing, per the choice made and the device.
  get wanted() {
    if (this.forced !== null) return this.forced;
    return this.applicable;
  }

  /// Called from `relayout()` in app.js, which already handles sizing
  /// afterwards — so this does NOT call `onResize` itself. If it did, the two
  /// would call each other without end.
  sync(hasTerminal = this.hasTerminal) {
    this.hasTerminal = hasTerminal;
    this.el.hidden = !(hasTerminal && this.wanted);
  }

  /// Turn it on or off by hand, regardless of the device.
  toggle() {
    this.forced = !(this.forced === null ? this.wanted : this.forced);
    localStorage.setItem(LS, this.forced ? '1' : '0');
    this.sync();
    this.paint();
    this.onResize();
  }

  get on() {
    return !this.el.hidden;
  }

  hit(btn) {
    const mod = btn.dataset.mod;
    if (mod) {
      this[mod] = !this[mod];
      this.paint();
      return;
    }
    if (btn.dataset.more !== undefined) {
      this.expanded = !this.expanded;
      this.paint();
      this.onResize();
      return;
    }
    if (btn.dataset.act === 'paste') {
      // Not a byte sequence: the clipboard has to be read here, in the click
      // gesture, or the browser refuses. What to do with the text is the
      // app's business (`onPaste` goes through xterm so bracketed paste works).
      this.onPaste?.();
      return;
    }
    if (btn.dataset.act === 'upload') {
      // Same constraint: a file picker only opens inside a user gesture.
      this.onUpload?.();
      return;
    }
    if (btn.dataset.act === 'mic') {
      this.dictate();
      return;
    }
    if (btn.dataset.act === 'hear') {
      this.hear();
      return;
    }
    if (btn.dataset.act === 'links') {
      this.onLinks?.();
      return;
    }
    if (btn.dataset.act === 'select') {
      this.onSelect?.();
      return;
    }
    const seq = btn.dataset.seq;
    if (seq === undefined) return;
    this.send(this.wrap(seq));
    this.paint();
  }

  /// Listen for one utterance and hand its text to `onSay`. A second tap
  /// while listening stops it.
  ///
  /// One utterance per tap, not a running dictation: Chrome on Android ends
  /// a "continuous" one by itself after each sentence and repeats what it
  /// already gave. The language is the browser's own, unless `sh.voice.lang`
  /// in localStorage names another (`id-ID`, `en-US`).
  dictate() {
    if (this.rec) {
      this.rec.stop();
      return;
    }
    const Rec = window.SpeechRecognition || window.webkitSpeechRecognition;
    if (!Rec || !window.isSecureContext) {
      this.onNote?.(
        window.isSecureContext
          ? 'This browser has no speech recognition — Chrome and Safari do.'
          : 'The microphone needs HTTPS: open sessionhub through local HTTPS or the tunnel.',
      );
      return;
    }
    const rec = new Rec();
    rec.lang = localStorage.getItem(LS_VOICE) || navigator.language;
    rec.onresult = (e) => {
      const said = [...e.results].filter((r) => r.isFinal).map((r) => r[0].transcript).join(' ').trim();
      if (said) this.onSay?.(said + ' ');
    };
    rec.onerror = (e) => {
      // Silence and a second tap are not failures.
      if (e.error === 'no-speech' || e.error === 'aborted') return;
      this.onNote?.(
        e.error === 'not-allowed' || e.error === 'service-not-allowed'
          ? 'The browser refused the microphone — allow it for this site and try again.'
          : `Dictation failed (${e.error}).`,
      );
    };
    rec.onend = () => {
      this.rec = null;
      this.paint();
    };
    this.rec = rec;
    try {
      rec.start();
    } catch {
      this.rec = null;
    }
    this.paint();
  }

  /// Record until the second tap (a minute at most), then have the recording
  /// turned into text and hand that to `onSay`.
  async hear() {
    if (this.tape) {
      this.tape.stop();
      return;
    }
    if (this.waiting) return;
    if (!navigator.mediaDevices?.getUserMedia || !window.MediaRecorder) {
      this.onNote?.(
        window.isSecureContext
          ? 'This browser cannot record.'
          : 'The microphone needs HTTPS: open sessionhub through local HTTPS or the tunnel.',
      );
      return;
    }
    let stream;
    try {
      stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    } catch {
      this.onNote?.('The browser refused the microphone — allow it for this site and try again.');
      return;
    }
    const tape = new MediaRecorder(stream);
    const parts = [];
    const cap = setTimeout(() => tape.stop(), 60_000);
    tape.ondataavailable = (e) => parts.push(e.data);
    tape.onstop = async () => {
      clearTimeout(cap);
      stream.getTracks().forEach((t) => t.stop());
      this.tape = null;
      this.waiting = true;
      this.paint();
      try {
        const said = await this.onHear(await wav16k(new Blob(parts)));
        if (said) this.onSay?.(said + ' ');
      } catch (e) {
        this.onNote?.(`Dictation failed: ${e.message}`);
      }
      this.waiting = false;
      this.paint();
    };
    this.tape = tape;
    tape.start();
    this.paint();
  }

  /// Wrap one piece of input with whatever modifier is armed.
  ///
  /// Used by typing from the on-screen keyboard too, not only by the keys in
  /// this bar — that is the whole point of Ctrl here: it waits for the next
  /// character, wherever it comes from.
  wrap(data) {
    let out = data;
    if (this.ctrl && data.length === 1) {
      const b = ctrlByte(data);
      if (b !== null) out = b;
    }
    if (this.ctrl) {
      this.ctrl = false;
      // The redraw is deferred: `wrap` is called from the middle of the input stream.
      queueMicrotask(() => this.paint());
    }
    return out;
  }

  paint() {
    this.el.textContent = '';
    this.el.appendChild(this.row(ROW1, true));
    if (this.expanded) this.el.appendChild(this.row(ROW2, false));
  }

  row(keys, withMore) {
    const r = document.createElement('div');
    // The first row must stay one line, its keys shrinking to fit; the second
    // holds more than a phone is wide, so it wraps instead of scrolling keys
    // out of sight with their labels cut.
    r.className = withMore ? 'krow' : 'krow kwrap';
    for (const k of keys) r.appendChild(this.key(k));
    if (withMore) {
      const more = document.createElement('button');
      more.type = 'button';
      more.className = 'kkey kmore' + (this.expanded ? ' on' : '');
      more.dataset.more = '';
      more.textContent = this.expanded ? '⌄' : '⋯';
      more.title = this.expanded ? 'Fewer keys' : 'More keys';
      r.appendChild(more);
    }
    return r;
  }

  key(k) {
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'kkey';
    b.textContent = k.label;
    if (k.title) b.title = k.title;
    if (k.mod) {
      b.dataset.mod = k.mod;
      // An armed modifier has to look armed — otherwise the next letter is a
      // surprise.
      if (this[k.mod]) b.classList.add('armed');
    } else if (k.act) {
      b.dataset.act = k.act;
      // Listening has to look like listening.
      if (k.act === 'mic' && this.rec) b.classList.add('armed');
      if (k.act === 'hear' && this.tape) b.classList.add('armed');
      if (k.act === 'hear' && this.waiting) b.textContent = '…';
    } else {
      b.dataset.seq = k.seq;
    }
    return b;
  }
}
