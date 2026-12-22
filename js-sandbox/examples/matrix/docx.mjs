import { Document, Packer, Paragraph, HeadingLevel, TextRun, Table, TableRow, TableCell, WidthType } from "npm:docx@9.16.2";

const cell = (text) => new TableCell({ children: [new Paragraph(String(text))], width: { size: 3000, type: WidthType.DXA } });
const doc = new Document({
  sections: [{
    children: [
      new Paragraph({ text: "Quarterly report", heading: HeadingLevel.HEADING_1 }),
      new Paragraph({ children: [new TextRun("Revenue grew "), new TextRun({ text: "12%", bold: true }), new TextRun(" quarter on quarter.")] }),
      new Table({ rows: [["Region", "Revenue"], ["North", 120], ["South", 95]].map((r) => new TableRow({ children: r.map(cell) })) }),
    ],
  }],
});
const tried = [];
let bytes;
for (const method of ["toArrayBuffer", "toBlob", "toBase64String"]) {
  if (typeof Packer[method] !== "function") { tried.push(`${method}: missing`); continue; }
  try {
    const out = await Packer[method](doc);
    bytes = method === "toBase64String" ? Uint8Array.from(atob(out), (c) => c.charCodeAt(0)) : out;
    tried.push(`${method}: ok`);
    break;
  } catch (e) {
    tried.push(`${method}: ${e.message}`);
  }
}
if (!bytes) throw new Error(tried.join("; "));
grengin.writeFile("report.docx", bytes);
export default { tried };
