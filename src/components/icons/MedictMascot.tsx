/** Medict's mascot microphone; the outline and face follow the theme (`mascot-line`). */
const MedictMascot = ({ className = "" }: { className?: string }) => {
  return (
    <svg
      viewBox="0 0 151 165"
      className={className}
      fill="none"
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
    >
      <path
        d="M22 76a53.5 53.5 0 0 0 107 0M75.5 130v22M50 157h51"
        className="stroke-mascot-line"
        strokeWidth="9"
        strokeLinecap="round"
      />
      <rect
        x="40"
        y="8"
        width="71"
        height="104"
        rx="35.5"
        fill="#fff"
        className="stroke-mascot-line"
        strokeWidth="7"
      />
      <ellipse cx="62" cy="52" rx="5.5" ry="9" className="fill-mascot-line" />
      <ellipse cx="89" cy="52" rx="5.5" ry="9" className="fill-mascot-line" />
      <path
        d="M63 75q12.5 12 25 0"
        className="stroke-mascot-line"
        strokeWidth="6"
        strokeLinecap="round"
      />
      <circle cx="53" cy="70" r="5" fill="#F9C5E8" />
      <circle cx="98" cy="70" r="5" fill="#F9C5E8" />
    </svg>
  );
};

export default MedictMascot;
