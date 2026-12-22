import pdfMake from "npm:pdfmake@0.3.16/build/pdfmake.js";
import vfs from "npm:pdfmake@0.3.16/build/vfs_fonts.js";

pdfMake.addVirtualFileSystem?.(vfs);
const doc = pdfMake.createPdf({ content: ["Hello from pdfmake"] });
grengin.writeFile("pdfmake.pdf", new Uint8Array(await doc.getBuffer()));
