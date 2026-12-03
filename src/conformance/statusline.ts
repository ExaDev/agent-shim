import { drawsNothing } from "../statusline/blank";
import { truncateToColumns, truncateWithEllipsis, visibleLength } from "../statusline/ansi";
import { graphemesOf } from "../statusline/graphemes";
import { numeric, text } from "./args";
import type { CaseTable } from "../../conformance/runner/run.mjs";

/** The functions of the statusline's text measurement (display width, grapheme cutting and truncation), by the name a `function` case gives. */
export const statuslineTable: CaseTable = {
  visibleLength: (value) => visibleLength(text(value)),
  truncateToColumns: (value, columns) => truncateToColumns(text(value), numeric(columns)),
  truncateWithEllipsis: (value, columns, ellipsis) => truncateWithEllipsis(text(value), numeric(columns), text(ellipsis)),
  drawsNothing: (value) => drawsNothing(text(value)),
  graphemesOf: (value) => graphemesOf(text(value)),
};
