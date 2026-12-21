import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { defaultKeymap, history, historyKeymap } from "@codemirror/commands";
import { EditorState, RangeSetBuilder } from "@codemirror/state";
import {
  Decoration,
  DecorationSet,
  EditorView,
  ViewPlugin,
  ViewUpdate,
  WidgetType,
  keymap,
} from "@codemirror/view";
import React, { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import i18n, { syncLanguageFromSettings } from "@/i18n";
import { getLanguageDirection } from "@/lib/utils/rtl";
import "./PreviewPanel.css";

interface PreviewPayload {
  token: number;
  finalText: string;
  rawTranscript: string;
  modeLabel: string;
}

// Key names — not translatable prose, kept as a constant so the
// i18next/no-literal-string lint rule doesn't treat them as untranslated text.
const KEY_CMD_RETURN = "⌘ Return";

const HEADING = /^#{1,3} /;
const BULLET = /^[-*] /;

class BulletWidget extends WidgetType {
  toDOM() {
    const el = document.createElement("span");
    el.className = "cm-bullet";
    el.textContent = "•";
    return el;
  }
  eq() {
    return true;
  }
}

const hidden = Decoration.replace({});
const bullet = Decoration.replace({ widget: new BulletWidget() });

/**
 * Live markdown rendering: headings and bullets are drawn styled while the
 * document stays plain markdown, so what is pasted is exactly what was typed.
 * The "# " and "- " markers are replaced inline (and treated as atomic), never
 * removed from the text.
 */
const markdownLook = ViewPlugin.fromClass(
  class {
    decorations: DecorationSet;
    atomic: DecorationSet;

    constructor(view: EditorView) {
      [this.decorations, this.atomic] = this.build(view);
    }

    update(update: ViewUpdate) {
      if (update.docChanged || update.viewportChanged) {
        [this.decorations, this.atomic] = this.build(update.view);
      }
    }

    build(view: EditorView): [DecorationSet, DecorationSet] {
      const all = new RangeSetBuilder<Decoration>();
      const atomic = new RangeSetBuilder<Decoration>();
      for (let n = 1; n <= view.state.doc.lines; n++) {
        const line = view.state.doc.line(n);
        const heading = HEADING.exec(line.text);
        if (heading) {
          all.add(line.from, line.from, Decoration.line({ class: "cm-h" }));
          all.add(line.from, line.from + heading[0].length, hidden);
          atomic.add(line.from, line.from + heading[0].length, hidden);
        } else if (BULLET.test(line.text)) {
          all.add(line.from, line.from, Decoration.line({ class: "cm-li" }));
          all.add(line.from, line.from + 2, bullet);
          atomic.add(line.from, line.from + 2, bullet);
        } else if (line.text === "") {
          all.add(line.from, line.from, Decoration.line({ class: "cm-blank" }));
        }
      }
      return [all.finish(), atomic.finish()];
    }
  },
  {
    decorations: (plugin) => plugin.decorations,
    provide: (plugin) =>
      EditorView.atomicRanges.of(
        (view) => view.plugin(plugin)?.atomic ?? Decoration.none,
      ),
  },
);

/** Enter in a bullet starts the next bullet; Enter on an empty one ends the list. */
function continueList(view: EditorView): boolean {
  const { state } = view;
  const sel = state.selection.main;
  if (!sel.empty) return false;
  const line = state.doc.lineAt(sel.head);
  const match = /^([-*] )(.*)$/.exec(line.text);
  if (!match || sel.head < line.from + 2) return false;
  if (match[2].trim() === "") {
    view.dispatch({
      changes: { from: line.from, to: line.to, insert: "" },
      selection: { anchor: line.from },
      userEvent: "delete",
    });
    return true;
  }
  view.dispatch({
    changes: { from: sel.head, insert: "\n- " },
    selection: { anchor: sel.head + 3 },
    userEvent: "input",
  });
  return true;
}

const PreviewPanel: React.FC = () => {
  const { t } = useTranslation();
  const [copied, setCopied] = useState(false);
  const [mounted, setMounted] = useState(false);
  const hostRef = useRef<HTMLDivElement>(null);
  const viewRef = useRef<EditorView | null>(null);
  const tokenRef = useRef(0);
  const actionsRef = useRef({ paste: () => {}, cancel: () => {} });
  const direction = getLanguageDirection(i18n.language);

  const currentText = () => viewRef.current?.state.doc.toString() ?? "";

  actionsRef.current = {
    paste: () => {
      invoke("preview_paste", { token: tokenRef.current, text: currentText() });
    },
    cancel: () => {
      invoke("preview_cancel", { token: tokenRef.current });
    },
  };

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;

    const makeState = (doc: string) =>
      EditorState.create({
        doc,
        extensions: [
          history(),
          markdownLook,
          EditorView.lineWrapping,
          EditorView.contentAttributes.of({
            "aria-label": t("preview.finalLabel"),
            spellcheck: "false",
          }),
          keymap.of([
            {
              key: "Mod-Enter",
              run: () => (actionsRef.current.paste(), true),
            },
            { key: "Escape", run: () => (actionsRef.current.cancel(), true) },
            { key: "Enter", run: continueList },
            ...defaultKeymap,
            ...historyKeymap,
          ]),
        ],
      });

    const view = new EditorView({ state: makeState(""), parent: host });
    viewRef.current = view;

    const applyPayload = async (payload: PreviewPayload) => {
      await syncLanguageFromSettings();
      tokenRef.current = payload.token;
      // A fresh state also resets undo history between previews.
      view.setState(makeState(payload.finalText));
      view.dispatch({ selection: { anchor: view.state.doc.length } });
      setCopied(false);
      // Replay the mount transition each time the panel is shown.
      setMounted(false);
      requestAnimationFrame(() => {
        setMounted(true);
        view.focus();
      });
    };

    const setup = async () => {
      const unlisten = await listen<PreviewPayload>("show-preview", (event) =>
        applyPayload(event.payload),
      );
      // Ready handshake: a payload emitted before this listener existed (cold
      // start, recreated window) is still pending on the backend — pull it.
      try {
        const pending = await invoke<PreviewPayload | null>("preview_pending");
        if (pending) await applyPayload(pending);
      } catch {
        // Nothing pending or backend unavailable; the event path still works.
      }
      return unlisten;
    };

    const unlistenPromise = setup();
    return () => {
      unlistenPromise.then((unlisten) => unlisten());
      view.destroy();
      viewRef.current = null;
    };
    // The editor is created once; later language changes only affect labels.
  }, []);

  const handleCopy = async () => {
    try {
      await invoke("preview_copy", {
        token: tokenRef.current,
        text: currentText(),
      });
      setCopied(true);
    } catch (error) {
      // The backend keeps the preview open when the clipboard write fails —
      // this panel is holding the only copy of the text, so leave it be.
      console.error("Failed to copy transcription:", error);
      setCopied(false);
    }
  };

  return (
    <div
      dir={direction}
      className={`preview-panel${mounted ? " is-mounted" : ""}`}
      onKeyDown={(e) => {
        // The editor handles these itself; this covers focus on a button.
        if (e.defaultPrevented) return;
        if (e.key === "Escape") {
          e.preventDefault();
          actionsRef.current.cancel();
        } else if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
          e.preventDefault();
          actionsRef.current.paste();
        }
      }}
    >
      <div className="preview-drag" data-tauri-drag-region />
      <div className="preview-editor" ref={hostRef} />
      <footer className="preview-actions">
        <div className="preview-spacer" data-tauri-drag-region />
        <button
          type="button"
          className="preview-btn"
          onClick={() => actionsRef.current.cancel()}
        >
          {t("preview.cancel")}
        </button>
        <button type="button" className="preview-btn" onClick={handleCopy}>
          {copied ? t("preview.copied") : t("preview.copy")}
        </button>
        <button
          type="button"
          className="preview-btn preview-btn-primary"
          onClick={() => actionsRef.current.paste()}
        >
          {t("preview.paste")}
          <span className="preview-key">{KEY_CMD_RETURN}</span>
        </button>
      </footer>
    </div>
  );
};

export default PreviewPanel;
