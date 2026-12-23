import { Document, Packer, Paragraph } from "https://esm.sh/docx@9.16.2?bundle&target=es2022";

const doc = new Document({ sections: [{ children: [new Paragraph("Loaded from esm.sh")] }] });
grengin.writeFile("esm.docx", await Packer.toBlob(doc));
