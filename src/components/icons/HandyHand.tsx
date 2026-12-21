/**
 * The app's mark: a speech bubble with sound bars. Drawn for this fork, not
 * Handy's hand; the file keeps upstream's name so its changes merge cleanly.
 */
const HandyHand = ({
  width,
  height,
}: {
  width?: number | string;
  height?: number | string;
  // The sidebar passes a className for its icons; the mark ignores it.
  className?: string;
}) => (
  <svg
    width={width || 126}
    height={height || 126}
    viewBox="0 0 64 64"
    className="fill-text"
    xmlns="http://www.w3.org/2000/svg"
  >
    <path
      fillRule="evenodd"
      d="M20 8H44A14 14 0 0 1 58 22V32A14 14 0 0 1 44 46H31L19 56V46A13.5 13.5 0 0 1 6 32V22A14 14 0 0 1 20 8ZM20 12.5A9.5 9.5 0 0 0 10.5 22V32A9.5 9.5 0 0 0 20 41.5H23.5V46.4L29.4 41.5H44A9.5 9.5 0 0 0 53.5 32V22A9.5 9.5 0 0 0 44 12.5ZM20.25 24.5a2.25 2.25 0 0 1 4.5 0V29.5a2.25 2.25 0 0 1-4.5 0ZM29.75 20a2.25 2.25 0 0 1 4.5 0V34a2.25 2.25 0 0 1-4.5 0ZM39.25 24.5a2.25 2.25 0 0 1 4.5 0V29.5a2.25 2.25 0 0 1-4.5 0Z"
    />
  </svg>
);

export default HandyHand;
