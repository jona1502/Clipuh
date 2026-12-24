import { featureIds, tourChapters } from "./features";

/**
 * Site-wide content and metadata. Single source for name, copy, navigation
 * and download availability; components read from here instead of
 * hardcoding strings or URLs.
 */

/** Homepage section ids used as in-page navigation targets. */
export const sections = {
  hero: "top",
  /** The app tour starts with the Capture chapter. */
  tour: tourChapters.capture.id,
  download: featureIds.cta,
} as const;

export interface NavLink {
  label: string;
  /** In-page anchor (`#id`) until the dedicated route exists. */
  href: string;
  /** Extra section ids the link covers for the active-link highlight. */
  spans?: string[];
}

export const site = {
  name: "clipuh",
  tagline: "Your best moments. Always captured.",
  description:
    "clipuh is a native game clipping app for Windows and Linux. Save the moments that matter instantly, control every audio source, and turn clips into highlights without leaving your game.",

  /**
   * Primary navigation: the four app tour chapters. Routes like /features
   * do not exist yet, so links point at homepage sections that are rendered
   * on the page. Never add a link whose target does not exist.
   */
  nav: [
    ...Object.values(tourChapters).map((c) => ({
      label: c.eyebrow,
      href: `#${c.id}`,
    })),
    { label: "Download", href: `#${sections.download}` },
  ] satisfies NavLink[],

  /** Public source repository and issue tracker. */
  repositoryUrl: "https://github.com/jona1502/Clipuh",
} as const;
