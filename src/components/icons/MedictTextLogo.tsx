const WORDMARK = "medict";

/** The "medict" wordmark; colours follow the theme (`logo-primary`). */
const MedictTextLogo = ({
  width,
  height,
  className,
}: {
  width?: number;
  height?: number;
  className?: string;
}) => {
  return (
    <svg
      width={width}
      height={height}
      className={className}
      viewBox="0 0 930 328"
      fill="none"
      xmlns="http://www.w3.org/2000/svg"
      role="img"
      aria-label="Medict"
    >
      <text
        x="465"
        y="240"
        textAnchor="middle"
        fontSize="250"
        fontWeight="800"
        letterSpacing="-6"
        className="logo-primary"
      >
        {WORDMARK}
      </text>
      <rect x="140" y="272" width="650" height="18" rx="9" fill="#F9C5E8" />
    </svg>
  );
};

export default MedictTextLogo;
