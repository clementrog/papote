/**
 * The app's mascot: a speech bubble with its hand up. Drawn for this fork, not
 * Handy's glove; the file keeps upstream's name so its changes merge cleanly.
 * The outline and face follow the theme (`mascot-line`).
 */
const HandyMascot = ({ className = "" }: { className?: string }) => {
  return (
    <svg
      viewBox="0 0 151 165"
      className={className}
      fill="none"
      strokeWidth="6"
      strokeLinecap="round"
      strokeLinejoin="round"
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      {/* The raised arm, behind the bubble */}
      <path
        d="M104 78c14-8 20-22 21-40"
        className="stroke-mascot-line"
        strokeWidth="20"
      />
      <path d="M104 78c14-8 20-22 21-40" stroke="#fff" strokeWidth="8" />
      <circle
        cx="126"
        cy="25"
        r="19"
        fill="#fff"
        className="stroke-mascot-line"
      />
      {/* The bubble */}
      <path
        d="M38 62h56a32 32 0 0 1 32 32v22a32 32 0 0 1-32 32H64l-26 14 3-14.5A32 32 0 0 1 6 116V94a32 32 0 0 1 32-32Z"
        fill="#fff"
        className="stroke-mascot-line"
      />
      {/* Eyes and smile */}
      <path
        d="M48 92v11M84 92v11"
        className="stroke-mascot-line"
        strokeWidth="10"
      />
      <path d="M52 119c8 9 20 9 28 0" className="stroke-mascot-line" />
    </svg>
  );
};

export default HandyMascot;
