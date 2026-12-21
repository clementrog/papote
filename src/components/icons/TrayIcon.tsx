/** The tray icon, the paths of src-tauri/icons/source/tray_*.svg; uses currentColor like a macOS template image. */
type TrayIconState = "idle" | "recording" | "transcribing";

const PATHS: Record<TrayIconState, string> = {
  idle: "M20 8H44A14 14 0 0 1 58 22V32A14 14 0 0 1 44 46H31L19 56V46A13.5 13.5 0 0 1 6 32V22A14 14 0 0 1 20 8ZM20 12.5A9.5 9.5 0 0 0 10.5 22V32A9.5 9.5 0 0 0 20 41.5H23.5V46.4L29.4 41.5H44A9.5 9.5 0 0 0 53.5 32V22A9.5 9.5 0 0 0 44 12.5ZM20.25 24.5a2.25 2.25 0 0 1 4.5 0V29.5a2.25 2.25 0 0 1-4.5 0ZM29.75 20a2.25 2.25 0 0 1 4.5 0V34a2.25 2.25 0 0 1-4.5 0ZM39.25 24.5a2.25 2.25 0 0 1 4.5 0V29.5a2.25 2.25 0 0 1-4.5 0Z",
  recording:
    "M20 8H44A14 14 0 0 1 58 22V32A14 14 0 0 1 44 46H31L19 56V46A13.5 13.5 0 0 1 6 32V22A14 14 0 0 1 20 8ZM20.25 24.5a2.25 2.25 0 0 1 4.5 0V29.5a2.25 2.25 0 0 1-4.5 0ZM29.75 20a2.25 2.25 0 0 1 4.5 0V34a2.25 2.25 0 0 1-4.5 0ZM39.25 24.5a2.25 2.25 0 0 1 4.5 0V29.5a2.25 2.25 0 0 1-4.5 0Z",
  transcribing:
    "M20 8H44A14 14 0 0 1 58 22V32A14 14 0 0 1 44 46H31L19 56V46A13.5 13.5 0 0 1 6 32V22A14 14 0 0 1 20 8ZM17.6 27a3.4 3.4 0 1 0 6.8 0a3.4 3.4 0 1 0-6.8 0ZM28.6 27a3.4 3.4 0 1 0 6.8 0a3.4 3.4 0 1 0-6.8 0ZM39.6 27a3.4 3.4 0 1 0 6.8 0a3.4 3.4 0 1 0-6.8 0Z",
};

const TrayIcon = ({
  state,
  size,
}: {
  state: TrayIconState;
  size: number | string;
}) => (
  <svg
    width={size}
    height={size}
    viewBox="0 0 64 64"
    className="fill-current"
    xmlns="http://www.w3.org/2000/svg"
  >
    <path fillRule="evenodd" d={PATHS[state]} />
  </svg>
);

export default TrayIcon;
