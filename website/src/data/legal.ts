/**
 * Who runs the site. While this is null, /impressum and /datenschutz are not
 * built and not linked, so no page with placeholder details can go live.
 * Fill in the real details and have the texts in src/pages/ checked first.
 */
export interface Operator {
  name: string;
  /** Postal address, one entry per line. */
  address: string[];
  email: string;
  phone?: string;
  vatId?: string;
}

export const operator = null as Operator | null;
