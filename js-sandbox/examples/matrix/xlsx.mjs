import * as XLSX from "npm:xlsx@0.18.5";

const sheet = XLSX.utils.aoa_to_sheet([["Region", "Q1", "Q2"], ["North", 120, 135], ["South", 95, 101], ["Total", { f: "SUM(B2:B3)" }, { f: "SUM(C2:C3)" }]]);
const book = XLSX.utils.book_new();
XLSX.utils.book_append_sheet(book, sheet, "Sales");
grengin.writeFile("sales.xlsx", new Uint8Array(XLSX.write(book, { type: "array", bookType: "xlsx" })));
grengin.writeFile("sales.csv", XLSX.utils.sheet_to_csv(sheet));
