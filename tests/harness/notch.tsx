// Dev-only harness for the notch overlay: renders the card without Tauri so
// its states and motion can be checked in a browser.
//
//   bunx vite dev, then open
//   http://localhost:1420/tests/harness/notch.html?screen=macbook&state=recording
//
// Query: screen=macbook|external, state=closed|arming|recording|working|live|
// liveLong|problem, plus `drive=1` to expose window.notch.set(state) for
// stepping through transitions from a script.
import React, { useEffect, useState } from "react";
import ReactDOM from "react-dom/client";
import NotchOverlay from "../../src/overlay/NotchOverlay";
import type { NotchGeometry, NotchMode } from "../../src/overlay/NotchOverlay";

type Scene =
  | "closed"
  | "arming"
  | "recording"
  | "working"
  | "live"
  | "liveLong"
  | "problem";

const SCREENS: Record<string, NotchGeometry> = {
  macbook: { notchWidth: 185, topHeight: 32 },
  external: { notchWidth: 0, topHeight: 30 },
};

const TEXT = {
  committed:
    "Move the recording overlay into the notch, keep it black, and make the motion feel like the Dynamic Island,",
  tentative: "then show me",
};
const LONG_TEXT = {
  committed: `${TEXT.committed} then show me how it behaves when I keep talking past the third line of the panel and the oldest line has to leave,`,
  tentative: "one line at a time",
};

const params = new URLSearchParams(location.search);
const geometry = SCREENS[params.get("screen") ?? "macbook"] ?? SCREENS.macbook;
document.getElementById("menubar")!.style.height = `${geometry.topHeight}px`;

const Harness: React.FC = () => {
  const [scene, setScene] = useState<Scene>(
    (params.get("state") as Scene) ?? "recording",
  );
  useEffect(() => {
    (window as unknown as { notch: unknown }).notch = { set: setScene };
  }, []);

  const mode: NotchMode =
    scene === "problem"
      ? "problem"
      : scene === "working"
        ? "working"
        : scene === "arming" || scene === "closed"
          ? "arming"
          : "recording";
  const text =
    scene === "live" ? TEXT : scene === "liveLong" ? LONG_TEXT : null;

  return (
    <NotchOverlay
      open={scene !== "closed"}
      geometry={geometry}
      mode={mode}
      levels={[0.08, 0.42, 1, 0.2, 0.05]}
      text={text}
      timer="0:12"
      problem="Could not paste. Handy menu › Copy Last Transcript."
      direction="ltr"
    />
  );
};

ReactDOM.createRoot(document.getElementById("root")!).render(<Harness />);
