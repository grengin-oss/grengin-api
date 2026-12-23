import ExcelJS from "npm:exceljs@4.4.0";

const book = new ExcelJS.Workbook();
book.addWorksheet("Sales").addRows([["Region", "Revenue"], ["North", 120]]);
grengin.writeFile("exceljs.xlsx", new Uint8Array(await book.xlsx.writeBuffer()));
