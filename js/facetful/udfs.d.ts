import type { UdfSignature, UdfVectorFn, UdfRowFn } from "./index.js";

export interface ReadyMadeUdf {
  name: string;
  signature: UdfSignature;
  fn: UdfVectorFn | UdfRowFn;
}

/**
 * The ready-made functions Facetful.open() registers by default: regexp,
 * regexp_matches, regexp_extract, regexp_replace, json_extract_string,
 * json_type, to_tz, date_add, country_name,
 * format_number, unaccent, url_host, geo_distance.
 */
export const udfs: ReadyMadeUdf[];
export default udfs;
