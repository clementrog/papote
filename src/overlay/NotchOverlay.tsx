import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import "./NotchOverlay.css";

/** Screen facts the backend sends as `notch-geometry` (see overlay.rs). */
export interface NotchGeometry {
  /** Width of the camera housing in points; 0 on a screen without one. */
  notchWidth: number;
  /** Height of the top row: the housing's, or the menu bar's without one. */
  topHeight: number;
}

export type NotchMode = "arming" | "recording" | "working" | "problem";

export interface NotchOverlayProps {
  /** False while the overlay is closed or closing. */
  open: boolean;
  geometry: NotchGeometry;
  mode: NotchMode;
  /** Bar levels, 0..1, one per bar. */
  levels: number[];
  /** Live text, or null when the session has none (the card stays compact). */
  text: { committed: string; tentative: string } | null;
  /** Elapsed capture time, shown next to live text. */
  timer: string;
  /** Sentence shown in the problem state. */
  problem: string;
  direction: "ltr" | "rtl";
}

export const NOTCH_BARS = 5;

// Card geometry in points. The Paper spec "Notch recording" is the reference;
// overlay.rs sizes its window to fit the widest of these.
const EAR_WIDTH = 46; // strip added on each side of the camera housing
const WING_WIDTH = 46; // extra strip per side once the panel opens
const TAB_WIDTH = 78; // screen without a housing: dot + bars
const SEED_WIDTH = 28; // what that tab grows out of, and shrinks back to
const PANEL_WIDTH = 368; // screen without a housing: live text / sentence
const PROBLEM_MAX_WIDTH = 420;
const LINE_HEIGHT = 21;
const TEXT_LINES = 3;
const TEXT_REGION = 6 + TEXT_LINES * LINE_HEIGHT + 17; // gap, lines, bottom
const PROBLEM_REGION = 4 + 20 + 14;

const barHeight = (level: number) =>
  Math.max(3, Math.min(16, 3 + Math.pow(Math.max(0, level), 0.7) * 13));

// Eight spokes, brightest at the top and fading backwards, so the wheel reads
// as turning clockwise.
const SPOKES = [
  { angle: 0, opacity: 1 },
  { angle: 45, opacity: 0.18 },
  { angle: 90, opacity: 0.24 },
  { angle: 135, opacity: 0.32 },
  { angle: 180, opacity: 0.42 },
  { angle: 225, opacity: 0.55 },
  { angle: 270, opacity: 0.7 },
  { angle: 315, opacity: 0.85 },
];

const NotchOverlay: React.FC<NotchOverlayProps> = ({
  open,
  geometry,
  mode,
  levels,
  text,
  timer,
  problem,
  direction,
}) => {
  // The first paint is always the closed shape, so a card that mounts already
  // open still plays its opening.
  const [mounted, setMounted] = useState(false);
  useEffect(() => {
    const id = requestAnimationFrame(() => setMounted(true));
    return () => cancelAnimationFrame(id);
  }, []);

  const hasHousing = geometry.notchWidth > 0;
  const top = geometry.topHeight;
  const isOpen = open && mounted;
  const isProblem = mode === "problem";
  const isLive = text !== null && !isProblem;

  // The live text scrolls a whole line at a time once it passes three lines;
  // the region itself never resizes.
  const textRef = useRef<HTMLParagraphElement>(null);
  const [scrolledLines, setScrolledLines] = useState(0);
  useLayoutEffect(() => {
    const el = textRef.current;
    if (!el) return;
    const lines = Math.round(el.offsetHeight / LINE_HEIGHT);
    setScrolledLines(Math.max(0, lines - TEXT_LINES));
  }, [text?.committed, text?.tentative]);

  // Without a housing the problem sentence sits in the tab itself, which widens
  // to fit it. Widths can't animate to `max-content`, so measure the sentence.
  const problemRef = useRef<HTMLSpanElement>(null);
  const [problemWidth, setProblemWidth] = useState(0);
  useLayoutEffect(() => {
    setProblemWidth(problemRef.current?.offsetWidth ?? 0);
  }, [problem]);

  const compactWidth = hasHousing
    ? geometry.notchWidth + 2 * EAR_WIDTH
    : TAB_WIDTH;
  const panelWidth = hasHousing
    ? geometry.notchWidth + 2 * (EAR_WIDTH + WING_WIDTH)
    : PANEL_WIDTH;

  // Closed: the housing itself, or a seed at the top edge that the tab grows
  // out of in both directions at once.
  let width = hasHousing ? geometry.notchWidth : SEED_WIDTH;
  let height = hasHousing ? top : 0;
  let radius = 10;
  if (isOpen) {
    if (isProblem && hasHousing) {
      width = panelWidth;
      height = top + PROBLEM_REGION;
      radius = 18;
    } else if (isProblem) {
      width = Math.min(
        PROBLEM_MAX_WIDTH,
        Math.max(TAB_WIDTH, problemWidth + 36),
      );
      height = top;
    } else if (isLive) {
      width = panelWidth;
      height = top + TEXT_REGION;
      radius = 22;
    } else {
      width = compactWidth;
      height = top;
    }
  }

  const classes = [
    "nx-card",
    isOpen ? "open" : "",
    hasHousing ? "has-housing" : "",
    isOpen && (isLive || isProblem) ? "panel" : "",
    isLive ? "live" : "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <div className="nx-stage">
      <div
        className={classes}
        data-mode={mode}
        style={
          {
            width: `${width}px`,
            height: `${height}px`,
            "--nx-radius": `${Math.min(radius, height)}px`,
            "--nx-top-h": `${top}px`,
            "--nx-housing-w": `${geometry.notchWidth}px`,
            "--nx-panel-w": `${panelWidth}px`,
          } as React.CSSProperties
        }
      >
        <div className="nx-clip">
          <div className="nx-top">
            <div className="nx-ear nx-ear-l">
              <span className="nx-dot" />
              <svg
                className="nx-spinner"
                viewBox="0 0 14 14"
                aria-hidden="true"
              >
                {SPOKES.map(({ angle, opacity }) => (
                  <path
                    key={angle}
                    d="M7 3.8 V1.2"
                    transform={`rotate(${angle} 7 7)`}
                    opacity={opacity}
                  />
                ))}
              </svg>
            </div>
            <div className="nx-housing" />
            <div className="nx-ear nx-ear-r">
              <div className="nx-bars">
                {levels.slice(0, NOTCH_BARS).map((level, i) => (
                  <i key={i} style={{ height: `${barHeight(level)}px` }} />
                ))}
              </div>
            </div>
          </div>
          <span className="nx-timer">{timer}</span>
          <div className="nx-text" dir={direction}>
            <p
              ref={textRef}
              style={{
                transform: `translateY(${-scrolledLines * LINE_HEIGHT}px)`,
              }}
            >
              <span>{text?.committed ? `${text.committed} ` : ""}</span>
              <span className="tentative">{text?.tentative ?? ""}</span>
            </p>
          </div>
          <span
            ref={problemRef}
            className="nx-problem"
            role="status"
            aria-live="polite"
            dir={direction}
          >
            {problem}
          </span>
        </div>
      </div>
    </div>
  );
};

export default NotchOverlay;
