import JSZip from "npm:jszip@3.10.1";

const zip = new JSZip();
zip.file("readme.txt", "Generated in the sandbox\n");
zip.folder("data").file("numbers.csv", "a,b\n1,2\n");
grengin.writeFile("bundle.zip", await zip.generateAsync({ type: "uint8array", compression: "DEFLATE" }));
