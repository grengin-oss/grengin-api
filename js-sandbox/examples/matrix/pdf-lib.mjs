import { PDFDocument, StandardFonts, rgb } from "npm:pdf-lib@1.17.1";

const pdf = await PDFDocument.create();
const page = pdf.addPage([595, 842]);
const font = await pdf.embedFont(StandardFonts.Helvetica);
const bold = await pdf.embedFont(StandardFonts.HelveticaBold);
page.drawText("Invoice #2026-042", { x: 50, y: 780, size: 22, font: bold, color: rgb(0.1, 0.2, 0.5) });
const rows = [["Consulting", 12, 150], ["Support plan", 1, 900], ["Training", 3, 400]];
let y = 720;
for (const [item, qty, price] of rows) {
  page.drawText(`${item}`, { x: 50, y, size: 12, font });
  page.drawText(`${qty} x ${price.toFixed(2)} EUR`, { x: 330, y, size: 12, font });
  y -= 22;
}
const total = rows.reduce((sum, [, qty, price]) => sum + qty * price, 0);
page.drawText(`Total: ${total.toFixed(2)} EUR`, { x: 330, y: y - 10, size: 14, font: bold });
grengin.writeFile("invoice.pdf", await pdf.save());
export default { total };
