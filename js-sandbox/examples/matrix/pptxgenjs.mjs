import PptxGenJS from "npm:pptxgenjs@4.0.1";

const pptx = new PptxGenJS();
const title = pptx.addSlide();
title.addText("Q3 review", { x: 0.5, y: 1.5, w: 9, h: 1, fontSize: 36, bold: true });
const chart = pptx.addSlide();
chart.addChart(pptx.ChartType.bar, [{ name: "Revenue", labels: ["North", "South"], values: [120, 95] }], { x: 0.5, y: 0.5, w: 9, h: 5 });
grengin.writeFile("review.pptx", await pptx.write({ outputType: "uint8array" }));
