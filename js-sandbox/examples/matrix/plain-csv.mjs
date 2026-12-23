const rows = Array.from({ length: 1000 }, (_, i) => [i, `item-${i}`, (i * 1.07).toFixed(2)]);
grengin.writeFile("items.csv", ["id,name,price", ...rows.map((r) => r.join(","))].join("\n"));
export default { rows: rows.length };
