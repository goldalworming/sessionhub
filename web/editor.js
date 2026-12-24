// Monaco, loaded lazily.
//
// Its loader is only injected when the first file is opened. As long as you
// only use terminals — which is the whole reason this app exists — those 4.9 MB
// are never requested at all.
//
// Only `editor` + `basic-languages` are vendored, not `language/`. Which means:
// full syntax highlighting, without the 7 MB TypeScript/HTML/CSS language
// service workers that spin up background processes of their own.

import { languageFor } from './fileicons.js';
import { touchOnlyDevice } from './touchscroll.js';

const LS_THEME = 'sh.editor.theme';
/// Kept in this browser rather than on the daemon: whether a long line should
/// fold is a question about the window you are reading it in, and a phone and a
/// laptop do not want the same answer.
const LS_WRAP = 'sh.editor.wrap';
/// Kept apart from the app theme, since code is read for long stretches and
/// that can be a different preference; but it follows the app until set.
const THEMES = ['dark', 'light', 'auto'];
/// Sound a browser plays in an <audio> as it is.
const AUDIO = /.(mp3|wav|ogg|oga|opus|m4a|aac|flac)$/i;
const SPEEDS = [1, 1.25, 1.5, 2];
const LS_SPEED = 'sh.audio.speed';

/// The keys a phone's keyboard cannot press, for the text editor: there is no
/// Ctrl to find with, no Esc to close the search, no arrows. Each is the id of
/// a Monaco command, run on the editor as its own key would.
const KEYS = [
  ['Esc', 'esc', 'Close the search, or drop the selection'],
  ['Tab', 'tab', 'Indent'],
  ['Find', 'actions.find', 'Find (Ctrl+F)'],
  ['Undo', 'undo', 'Undo (Ctrl+Z)'],
  ['Redo', 'redo', 'Redo (Ctrl+Y)'],
  ['All', 'all', 'Select all (Ctrl+A)'],
  ['←', 'cursorLeft', 'Left'],
  ['↑', 'cursorUp', 'Up'],
  ['↓', 'cursorDown', 'Down'],
  ['→', 'cursorRight', 'Right'],
];

let loading = null;

function loadMonaco() {
  if (loading) return loading;
  loading = new Promise((resolve, reject) => {
    const s = document.createElement('script');
    s.src = '/vendor/monaco/vs/loader.js';
    s.onload = () => {
      // Without this Monaco spins up web workers for language services that
      // were deliberately left out, and the console fills with 404s.
      window.MonacoEnvironment = { getWorker: () => null };
      window.require.config({ paths: { vs: '/vendor/monaco/vs' } });
      window.require(['vs/editor/editor.main'], () => resolve(window.monaco), reject);
    };
    s.onerror = () => reject(new Error('could not load the editor'));
    document.head.appendChild(s);
  });
  return loading;
}

export class Editor {
  /// `onSave(path, text)` saves a file. `appTheme()` returns the app theme, used
  /// when the editor mode is "auto". `onDirty()` is called when the saved/dirty
  /// state changes, so the tab bar can mark it.
  constructor(root, { save, theme, dirty, projectRoot, via, menu, reload }) {
    this.onSave = save;
    /// Asks the daemon for the file again; its answer comes back via `load`.
    this.onReload = reload;
    /// The file a reload was asked for: its answer replaces the copy here
    /// even when that copy has edits, which an ordinary reopen keeps.
    this.forceReload = null;
    this.appTheme = theme;
    this.onDirty = dirty;
    this.projectRoot = projectRoot;
    this.machineVia = via || (() => '');
    this.onMenu = menu;
    this.monaco = null;
    this.editor = null;
    /// Which (machine, project) the open files belong to. Everything below is
    /// keyed by it as well as by path: two machines have the same paths far
    /// more often than not, and one Monaco model shared between them would put
    /// one machine's edits on the other's disk.
    this.scope = '';
    /// scope+path -> model. Switching tabs restores each file's cursor position
    /// and undo history.
    this.models = new Map();
    /// scope+path -> { name, size, truncated, binary }
    this.meta = new Map();
    this.current = null;
    this.dirty = new Set();
    this.mode = THEMES.includes(localStorage.getItem(LS_THEME))
      ? localStorage.getItem(LS_THEME)
      : 'auto';
    this.wrap = localStorage.getItem(LS_WRAP) === 'on';

    this.el = document.createElement('div');
    this.el.id = 'editor';
    this.el.hidden = true;
    this.el.innerHTML =
      '<div class="ehead">' +
      '<span class="ecrumb"></span>' +
      '<span class="enote"></span>' +
      '<button class="emore" title="More">⋯</button>' +
      '<button class="esave" title="Save (Ctrl+S)">Save</button>' +
      '</div>' +
      '<div class="ebody"></div>' +
      '<div class="ediff" hidden></div>' +
      '<div class="eimg"><img alt="" /></div>' +
      '<div class="eaudio" hidden><audio controls preload="metadata"></audio>' +
      '<div class="eastate"></div>' +
      `<div class="espeed">${SPEEDS.map((s) => `<button data-speed="${s}">${s}×</button>`).join('')}</div></div>` +
      '<div class="eplace">Loading the editor…</div>' +
      // Last, and shown only beside the text editor (`.ebody[hidden] ~ .ekeys`).
      `<div class="ekeys krow" hidden>${KEYS.map(([label, cmd, title]) => `<button type="button" class="kkey" data-cmd="${cmd}" title="${title}">${label}</button>`).join('')}</div>`;
    root.appendChild(this.el);

    const keys = this.el.querySelector('.ekeys');
    keys.hidden = !touchOnlyDevice();
    // `pointerdown`, and prevented: a tap that took the focus would close the
    // phone's keyboard on every key.
    keys.addEventListener('pointerdown', (e) => {
      const cmd = e.target.closest('button')?.dataset.cmd;
      if (!cmd || !this.editor) return;
      e.preventDefault();
      this.pressKey(cmd);
    });

    this.noteEl = this.el.querySelector('.enote');
    this.crumbEl = this.el.querySelector('.ecrumb');
    this.saveBtn = this.el.querySelector('.esave');
    this.moreBtn = this.el.querySelector('.emore');
    this.bodyEl = this.el.querySelector('.ebody');
    this.diffEl = this.el.querySelector('.ediff');
    /// scope+key -> { original, modified } models, for the diff tabs.
    this.diffs = new Map();
    this.differ = null;
    this.imgWrap = this.el.querySelector('.eimg');
    this.imgEl = this.imgWrap.querySelector('img');
    this.placeEl = this.el.querySelector('.eplace');
    this.audioWrap = this.el.querySelector('.eaudio');
    this.audioEl = this.audioWrap.querySelector('audio');
    // Faster without the chipmunk voice: the pitch is kept as the speed
    // changes. `default…` too, because a new `src` resets the rate to it.
    this.audioEl.preservesPitch = true;
    this.audioEl.webkitPreservesPitch = true;
    const setSpeed = (s) => {
      this.audioEl.defaultPlaybackRate = this.audioEl.playbackRate = s;
      for (const b of this.audioWrap.querySelectorAll('[data-speed]')) {
        b.classList.toggle('on', Number(b.dataset.speed) === s);
      }
    };
    const kept = Number(localStorage.getItem(LS_SPEED));
    setSpeed(SPEEDS.includes(kept) ? kept : 1);
    this.audioWrap.querySelector('.espeed').onclick = (e) => {
      const s = Number(e.target.dataset?.speed);
      if (!s) return;
      setSpeed(s);
      localStorage.setItem(LS_SPEED, String(s));
    };

    // The real dimensions are only known once the image has loaded; that is the
    // detail most often wanted when opening an asset.
    this.imgEl.onload = () => {
      const meta = this.meta.get(this.key(this.current));
      if (meta) {
        meta.dims = `${this.imgEl.naturalWidth}×${this.imgEl.naturalHeight}`;
        this.paintHead();
      }
    };
    // A sound that is still on its way says so: over a phone's connection the
    // player otherwise sits there looking broken. `suspend` clears it too —
    // a phone that will not fetch before the first tap is not loading.
    const state = this.audioWrap.querySelector('.eastate');
    for (const ev of ['loadstart', 'waiting']) {
      this.audioEl.addEventListener(ev, () => (state.textContent = 'Loading the sound…'));
    }
    for (const ev of ['loadedmetadata', 'canplay', 'playing', 'suspend', 'emptied']) {
      this.audioEl.addEventListener(ev, () => (state.textContent = ''));
    }
    // Too large for /api/file (25 MB), or a format this browser cannot play.
    // The browser's own reason is shown: it is the only clue from a phone.
    this.audioEl.onerror = () => {
      if (this.audioWrap.hidden || !this.audioEl.getAttribute('src')) return;
      const err = this.audioEl.error;
      const why = err ? ` (${['', 'stopped', 'network', 'decode', 'not supported'][err.code] || err.code}${err.message ? ': ' + err.message : ''})` : '';
      this.audioWrap.hidden = true;
      this.placeEl.hidden = false;
      this.placeEl.textContent = `This sound could not be played here${why} — download it from ⋯ instead.`;
    };
    this.imgEl.onerror = () => {
      this.imgWrap.hidden = true;
      this.placeEl.hidden = false;
      this.placeEl.textContent = 'That image could not be loaded.';
    };

    this.saveBtn.onclick = () => this.save();
    this.moreBtn.onclick = (e) => {
      e.stopPropagation();
      const r = this.moreBtn.getBoundingClientRect();
      this.onMenu(r.right, r.bottom + 4, this.moreItems());
    };
    this.el.classList.toggle('dark', this.resolvedTheme() === 'vs-dark');
  }

  /// The URL `/api/file` answers this path on, carrying `via` when it belongs
  /// to a paired machine rather than this one.
  fileUrl(path = this.current) {
    const via = this.machineVia();
    return (
      `/api/file?path=${encodeURIComponent(path)}` +
      (via ? `&via=${encodeURIComponent(via)}` : '')
    );
  }

  /// Everything besides Save, gathered behind the one button that opens them —
  /// wrap and theme apply to every text file, viewing rendered to HTML and markdown,
  /// and a binary or an image has neither a wrap nor a theme to speak of.
  /// Download applies to anything, so it sits outside that check.
  moreItems() {
    const meta = this.meta.get(this.key(this.current));
    const items = [];
    if (!meta?.binary && !meta?.image) {
      items.push({
        label: 'Wrap long lines',
        on: this.wrap,
        run: () => {
          this.wrap = !this.wrap;
          localStorage.setItem(LS_WRAP, this.wrap ? 'on' : 'off');
          this.applyWrap();
        },
      });
      items.push({
        // Cycling on click is the button's old behaviour; the label states
        // the current value, not a running explanation of what a click does.
        label: `Theme: ${this.mode}`,
        run: () => {
          this.mode = THEMES[(THEMES.indexOf(this.mode) + 1) % THEMES.length];
          localStorage.setItem(LS_THEME, this.mode);
          this.applyTheme();
        },
      });
    }
    // An agent rewriting a file you are reading is the usual reason: the
    // tab still shows the copy from when it was opened.
    if (this.current && !meta?.diff && !meta?.binary && !meta?.image) {
      const key = this.key(this.current);
      items.push({
        label: this.dirty.has(key) ? 'Reload from disk, dropping edits' : 'Reload from disk',
        run: () => {
          this.forceReload = key;
          this.onReload(this.current);
        },
      });
    }
    // Only an HTML file has a rendered form worth a tab of its own.
    if (/\.html?$/i.test(meta?.name || '')) {
      items.push({
        label: 'Open rendered, in a new tab',
        run: () => window.open(this.fileUrl(), '_blank', 'noopener'),
      });
    }
    // Markdown too, turned into a page by the daemon (`render=md`). Like the
    // HTML above, it is the file on disk: save first to see an edit.
    if (/\.(md|markdown)$/i.test(meta?.name || '')) {
      items.push({
        label: 'Open rendered, in a new tab',
        run: () => window.open(`${this.fileUrl()}&render=md`, '_blank', 'noopener'),
      });
    }
    if (this.current && !meta?.diff) {
      items.push({
        label: 'Download',
        run: () => {
          // A real click, not `window.open`: that is what makes the browser
          // save the file instead of trying to display it.
          const a = document.createElement('a');
          a.href = this.fileUrl();
          a.download = meta?.name || '';
          a.click();
        },
      });
    }
    return items;
  }

  /// Fold long lines, or let them run off to the right.
  ///
  /// An editor option rather than a model one, so it holds for every file
  /// opened afterwards without being set again on each.
  applyWrap() {
    if (this.editor) this.editor.updateOptions({ wordWrap: this.wrap ? 'on' : 'off' });
    if (this.differ) this.differ.updateOptions({ wordWrap: this.wrap ? 'on' : 'off' });
  }

  get open() {
    return !this.el.hidden;
  }

  /// The panel says which (machine, project) is showing; every lookup below is
  /// answered within it.
  setScope(scope) {
    this.scope = scope || '';
  }

  key(path) {
    return `${this.scope}\u0000${path}`;
  }

  /// Whether this file has been fetched already, in this scope. A tab restored
  /// from storage has not been, and asks for its contents when it is chosen.
  has(path) {
    return this.meta.has(this.key(path));
  }

  isDirty(path) {
    return this.dirty.has(this.key(path));
  }

  get hasUnsaved() {
    return this.dirty.size > 0;
  }

  /// A new file from the daemon.
  async load(file) {
    const key = this.key(file.path);
    this.meta.set(key, {
      name: file.name,
      size: file.size,
      truncated: file.truncated,
      binary: file.binary,
      image: file.image,
      audio: file.binary && AUDIO.test(file.name),
    });
    this.current = file.path;
    this.el.hidden = false;
    this.paintHead();

    if (file.image) {
      this.showImage(file.path);
      return;
    }
    if (this.meta.get(key).audio) {
      this.showAudio(file.path, true);
      return;
    }
    if (file.binary) {
      this.hideAll();
      this.placeEl.hidden = false;
      this.placeEl.textContent = `${file.name} is a binary file (${kb(file.size)}).`;
      return;
    }
    this.imgWrap.hidden = true;
    this.diffEl.hidden = true;
    this.bodyEl.hidden = false;
    this.placeEl.hidden = false;
    this.placeEl.textContent = 'Loading the editor…';

    let monaco;
    try {
      monaco = await loadMonaco();
    } catch {
      this.placeEl.textContent = 'The editor could not be loaded.';
      return;
    }
    this.placeEl.hidden = true;
    this.monaco = monaco;
    this.ensureEditor(monaco);

    let model = this.models.get(key);
    if (!model || model.isDisposed()) {
      model = monaco.editor.createModel(file.text, languageFor(file.name));
      // `key` and not `this.key(...)`: a model belongs to the scope it was born
      // in for as long as it lives, and by the time an edit lands the panel may
      // be showing another project entirely.
      model.onDidChangeContent(() => {
        if (!this.dirty.has(key)) {
          this.dirty.add(key);
          this.onDirty();
        }
        if (this.current === file.path) this.paintHead();
      });
      this.models.set(key, model);
    } else if (this.forceReload === key || !this.dirty.has(key)) {
      // The file changed on disk while our copy was still unedited, or a
      // reload was asked for. Where you were reading stays where it was.
      if (model.getValue() !== file.text) {
        const view = this.editor.getModel() === model ? this.editor.saveViewState() : null;
        model.setValue(file.text);
        if (view) this.editor.restoreViewState(view);
      }
      // `setValue` counts as an edit; what is showing is what is on disk.
      if (this.dirty.delete(key)) {
        this.onDirty();
        this.paintHead();
      }
    }
    if (this.forceReload === key) this.forceReload = null;
    this.attach(file.path);
  }

  /// A changed file, its snapshot on the left and what is on disk now on the
  /// right. Read-only: the snapshot is not something to edit, and the right side
  /// is edited in the file's own tab.
  async loadDiff(key, { name, real, status, before, after }) {
    const k = this.key(key);
    this.meta.set(k, { name, real, status, diff: true });
    this.current = key;
    this.el.hidden = false;
    this.paintHead();
    this.hideAll();
    this.placeEl.hidden = false;
    this.placeEl.textContent = 'Loading the editor…';
    let monaco;
    try {
      monaco = await loadMonaco();
    } catch {
      this.placeEl.textContent = 'The editor could not be loaded.';
      return;
    }
    this.monaco = monaco;
    let pair = this.diffs.get(k);
    if (pair) {
      // Asked again: the agent may have written more since.
      if (pair.original.getValue() !== before) pair.original.setValue(before);
      if (pair.modified.getValue() !== after) pair.modified.setValue(after);
    } else {
      const lang = languageFor(name);
      pair = { original: monaco.editor.createModel(before, lang), modified: monaco.editor.createModel(after, lang) };
      this.diffs.set(k, pair);
    }
    if (this.current === key) this.showDiff(key);
  }

  showDiff(key) {
    const pair = this.diffs.get(this.key(key));
    if (!pair || !this.monaco) return;
    this.hideAll();
    this.diffEl.hidden = false;
    if (!this.differ) {
      this.differ = this.monaco.editor.createDiffEditor(this.diffEl, {
        automaticLayout: true,
        readOnly: true,
        originalEditable: false,
        theme: this.resolvedTheme(),
        fontSize: 13,
        fontFamily: getComputedStyle(document.documentElement).getPropertyValue('--mono').trim(),
        minimap: { enabled: false },
        scrollBeyondLastLine: false,
        wordWrap: this.wrap ? 'on' : 'off',
        // Side by side when there is room, one column with both sides
        // interleaved when there is not — a phone, a narrow panel.
        useInlineViewWhenSpaceIsLimited: true,
      });
    }
    this.differ.setModel(pair);
  }

  /// Switch to a file whose model already exists.
  select(path) {
    this.current = path;
    this.el.hidden = false;
    const meta = this.meta.get(this.key(path));
    this.paintHead();
    if (meta?.diff) {
      this.showDiff(path);
      return;
    }
    if (meta?.image) {
      this.showImage(path);
      return;
    }
    if (meta?.audio) {
      this.showAudio(path);
      return;
    }
    if (meta?.binary) {
      this.hideAll();
      this.placeEl.hidden = false;
      this.placeEl.textContent = `${meta.name} is a binary file (${kb(meta.size)}).`;
      return;
    }
    this.imgWrap.hidden = true;
    this.diffEl.hidden = true;
    this.bodyEl.hidden = false;
    this.placeEl.hidden = true;
    this.attach(path);
  }

  hideAll() {
    this.bodyEl.hidden = true;
    this.diffEl.hidden = true;
    this.imgWrap.hidden = true;
    this.audioWrap.hidden = true;
    this.placeEl.hidden = true;
  }

  /// Nothing is showing any more — the last tab closed, or the panel moved to a
  /// project with none open. The models stay; only the view is emptied.
  clear() {
    this.current = null;
    this.hideAll();
  }

  /// The image bytes are fetched over `GET /api/file`, not over the WebSocket:
  /// the browser can cache them, and there is no base64 swelling. The token
  /// rides along in the cookie set when the page was opened.
  showImage(path) {
    this.hideAll();
    this.imgWrap.hidden = false;
    // `via` names the machine that owns the file. Without it this asks the
    // daemon the browser is talking to, which for a paired machine is the wrong
    // disk — it would answer with its own file at that path, or with nothing.
    const via = this.machineVia();
    const url =
      `/api/file?path=${encodeURIComponent(path)}` +
      (via ? `&via=${encodeURIComponent(via)}` : '');
    if (this.imgEl.getAttribute('src') !== url) this.imgEl.src = url;
    this.imgEl.alt = this.meta.get(this.key(path))?.name || '';
  }

  /// Played straight from `/api/file`, like an image. Going to another tab
  /// leaves it playing; closing its tab or opening other sound stops it.
  /// `fresh` is a reopen, which may be a new version of the file.
  showAudio(path, fresh = false) {
    this.hideAll();
    this.audioWrap.hidden = false;
    const url = this.fileUrl(path);
    if (fresh || this.audioEl.dataset.path !== path) {
      this.audioEl.dataset.path = path;
      this.audioEl.src = fresh ? `${url}&r=${Date.now()}` : url;
    }
  }

  attach(path) {
    const model = this.models.get(this.key(path));
    if (!this.editor || !model) return;
    this.editor.setModel(model);
    this.editor.updateOptions({ readOnly: !!this.meta.get(this.key(path))?.truncated });
    this.editor.focus();
  }

  ensureEditor(monaco) {
    if (this.editor) return;
    this.editor = monaco.editor.create(this.bodyEl, {
      automaticLayout: true,
      theme: this.resolvedTheme(),
      fontSize: 13,
      fontFamily: getComputedStyle(document.documentElement).getPropertyValue('--mono').trim(),
      minimap: { enabled: false },
      scrollBeyondLastLine: false,
      wordWrap: this.wrap ? 'on' : 'off',
      renderWhitespace: 'selection',
      // Without a language service, autocomplete only offers words already in
      // the file — a distraction that does not help.
      quickSuggestions: false,
      occurrencesHighlight: 'off',
    });
    this.editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyS, () => this.save());
  }

  /// One key of the touch bar (`KEYS`).
  pressKey(cmd) {
    const ed = this.editor;
    if (cmd === 'esc') {
      // What Esc does on a keyboard: the search first, the selection after.
      const find = ed.getContribution('editor.contrib.findController');
      cmd = find?.getState().isRevealed ? 'closeFindWidget' : 'cancelSelection';
    }
    // Asked of the model, not as commands: Monaco's own undo and select-all
    // go to whatever has the focus, and with the keyboard down nothing has.
    if (cmd === 'undo' || cmd === 'redo') ed.getModel()?.[cmd]();
    else if (cmd === 'all') ed.setSelection(ed.getModel().getFullModelRange());
    else ed.trigger('keys', cmd, null);
  }

  /// Drop a file along with its model.
  drop(path) {
    const key = this.key(path);
    const model = this.models.get(key);
    if (model && !model.isDisposed()) model.dispose();
    this.models.delete(key);
    const pair = this.diffs.get(key);
    if (pair) {
      // Detached first: a diff editor still showing a disposed model throws.
      if (this.differ?.getModel()?.modified === pair.modified) this.differ.setModel(null);
      pair.original.dispose();
      pair.modified.dispose();
      this.diffs.delete(key);
    }
    if (this.audioEl.dataset.path === path) {
      this.audioEl.pause();
      this.audioEl.removeAttribute('src');
      delete this.audioEl.dataset.path;
    }
    this.meta.delete(key);
    this.dirty.delete(key);
    if (this.current === path) this.current = null;
  }

  relayout() {
    if (this.editor) this.editor.layout();
    if (this.differ) this.differ.layout();
  }

  // ------------------------------------------------------------------ theme

  resolvedTheme() {
    const dark = this.mode === 'dark' || (this.mode === 'auto' && this.appTheme() === 'dark');
    return dark ? 'vs-dark' : 'vs';
  }

  applyTheme() {
    if (this.monaco) this.monaco.editor.setTheme(this.resolvedTheme());
    this.el.classList.toggle('dark', this.resolvedTheme() === 'vs-dark');
    this.onDirty(); // bar tab ikut menyesuaikan warnanya
  }

  /// The app theme changed; only meaningful when the editor mode is "auto".
  appThemeChanged() {
    if (this.mode === 'auto') this.applyTheme();
  }

  // ------------------------------------------------------------------- save

  /// The folder trail from the project root down to the file, like
  /// `src > render.h`. Shown relative to the project rather than as a full path:
  /// a prefix repeated on every row tells you nothing.
  paintCrumb() {
    const path = this.meta.get(this.key(this.current))?.real || this.current;
    if (!path) {
      this.crumbEl.textContent = '';
      return;
    }
    const root = this.projectRoot();
    let rel = path;
    if (root && path.toLowerCase().startsWith(root.path.toLowerCase())) {
      rel = path.slice(root.path.length).replace(/^[\\/]+/, '');
    }
    const parts = rel.split(/[\\/]/).filter(Boolean);
    // <bdi> so trimming from the left does not move the slashes around.
    this.crumbEl.textContent = '';
    const bdi = document.createElement('bdi');
    bdi.textContent = parts.join(' \u203a ');
    this.crumbEl.appendChild(bdi);
    this.crumbEl.title = path;
  }

  paintHead() {
    this.paintCrumb();
    const meta = this.meta.get(this.key(this.current));
    if (!meta) return;
    if (meta.diff) {
      this.noteEl.textContent = `${meta.status} · read-only`;
      this.saveBtn.disabled = true;
      this.saveBtn.classList.remove('on');
      return;
    }
    const bits = [kb(meta.size)];
    if (meta.dims) bits.push(meta.dims);
    if (meta.truncated) bits.push('first 2 MB only — read-only');
    if (this.dirty.has(this.key(this.current))) bits.push('unsaved');
    this.noteEl.textContent = bits.join(' · ');
    this.saveBtn.disabled = meta.truncated || meta.binary || meta.image;
    this.saveBtn.classList.toggle('on', this.dirty.has(this.key(this.current)));
  }

  /// Saving sends the path down the current machine's connection. That is only
  /// safe because the open files are scoped: what is on screen always belongs to
  /// the machine the socket goes to, so the same path on another machine cannot
  /// be the thing being written.
  save() {
    if (!this.editor || !this.current || this.saveBtn.disabled) return;
    const model = this.models.get(this.key(this.current));
    if (!model) return;
    this.saveBtn.textContent = 'Saving…';
    this.onSave(this.current, model.getValue());
  }

  saved(path) {
    this.dirty.delete(this.key(path));
    this.saveBtn.textContent = 'Save';
    if (this.current === path) this.paintHead();
    this.onDirty();
  }

  failed() {
    this.saveBtn.textContent = 'Save';
  }
}

function kb(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1048576).toFixed(1)} MB`;
}
