import { APP_NAME } from "@/lib/brand";

/**
 * The app's name as a wordmark, scaled to `width`. Plain text, not Handy's
 * drawn logo; the file keeps upstream's name so its changes merge cleanly.
 */
const HandyTextLogo = ({
  width = 120,
  className = "",
}: {
  width?: number;
  className?: string;
}) => (
  <svg
    width={width}
    viewBox="0 0 120 30"
    className={`fill-text ${className}`}
    role="img"
    aria-label={APP_NAME}
    xmlns="http://www.w3.org/2000/svg"
  >
    <text
      x="60"
      y="22"
      textAnchor="middle"
      textLength={APP_NAME.length > 9 ? 118 : undefined}
      lengthAdjust="spacingAndGlyphs"
      fontSize="23"
      fontWeight="700"
      letterSpacing="-0.4"
    >
      {APP_NAME}
    </text>
  </svg>
);

export default HandyTextLogo;
