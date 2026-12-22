import { validateChart, assembleVegaLite } from "npm:flint-chart@1.2.1";

const input = {
  data: { values: [{ region: "North", revenue: 120 }, { region: "South", revenue: 90 }, { region: "East", revenue: 150 }] },
  semantic_types: { region: "Category", revenue: "Quantity" },
  chart_spec: { chartType: "Bar Chart", encodings: { x: { field: "region" }, y: { field: "revenue" } } },
};
const ok = validateChart(input, "vegalite");
const bad = validateChart({ ...input, chart_spec: { chartType: "Bar Chart", encodings: { x: { field: "nope" } } } }, "vegalite");
const spec = assembleVegaLite(input);
export default { ok: { valid: ok.valid, errors: ok.errors }, bad: { valid: bad.valid, errors: bad.errors.map((e) => e.message ?? e) }, mark: spec.mark, schema: spec.$schema };
