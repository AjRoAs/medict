/** Medict's microphone mark, drawn in the current text colour. */
const MedictHand = ({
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
    height={height || 135}
    viewBox="0 0 64 64"
    className="stroke-text"
    fill="none"
    strokeWidth="5"
    strokeLinecap="round"
    strokeLinejoin="round"
    xmlns="http://www.w3.org/2000/svg"
  >
    <rect x="21" y="5" width="22" height="34" rx="11" />
    <path d="M12 29a20 20 0 0 0 40 0M32 49v9M21 59h22" />
  </svg>
);

export default MedictHand;
