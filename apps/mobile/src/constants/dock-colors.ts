export const DockColors = {
  light: {
    record: {
      fill: "linear-gradient(to bottom, #FFF3C6, #FCDA86)",
      pressedFill: "linear-gradient(to bottom, #F9D783, #FCE39F)",
      base: "#FCDA86",
      border: "rgba(180, 83, 9, 0.35)",
      ink: "#1C1917",
      shadow:
        "inset 0px 1px 0px rgba(255, 255, 255, 0.7), inset 0px -1px 0px rgba(180, 83, 9, 0.2), 0px 1px 1px rgba(180, 83, 9, 0.25), 0px 6px 20px rgba(0, 0, 0, 0.1)",
      pressedShadow:
        "inset 0px 1px 0px rgba(180, 83, 9, 0.25), 0px 1px 2px rgba(0, 0, 0, 0.08)",
    },
    live: {
      fill: "linear-gradient(to bottom, #FFFAFA, #FEECEC)",
      base: "#FEECEC",
      border: "rgba(220, 38, 38, 0.35)",
      ink: "#C81E1E",
      shadow:
        "inset 0px 1px 0px rgba(255, 255, 255, 0.9), inset 0px -1px 0px rgba(220, 38, 38, 0.2), 0px 1px 1px rgba(220, 38, 38, 0.25), 0px 6px 20px rgba(0, 0, 0, 0.1)",
    },
  },
  dark: {
    record: {
      fill: "linear-gradient(to bottom, #DDB365, #C4934A)",
      pressedFill: "linear-gradient(to bottom, #BC8B42, #D0A358)",
      base: "#C4934A",
      border: "rgba(92, 64, 18, 0.6)",
      ink: "#1C1917",
      shadow:
        "inset 0px 1px 0px rgba(255, 255, 255, 0.35), inset 0px -1px 0px rgba(92, 64, 18, 0.2), 0px 1px 1px rgba(92, 64, 18, 0.5), 0px 6px 20px rgba(0, 0, 0, 0.32)",
      pressedShadow:
        "inset 0px 1px 0px rgba(92, 64, 18, 0.25), 0px 1px 2px rgba(0, 0, 0, 0.3)",
    },
    live: {
      fill: "linear-gradient(to bottom, #33201E, #2B1A18)",
      base: "#2B1A18",
      border: "rgba(153, 27, 27, 0.6)",
      ink: "#F87171",
      shadow:
        "inset 0px 1px 0px rgba(255, 255, 255, 0.08), inset 0px -1px 0px rgba(153, 27, 27, 0.2), 0px 1px 1px rgba(153, 27, 27, 0.5), 0px 6px 20px rgba(0, 0, 0, 0.32)",
    },
  },
} as const;
