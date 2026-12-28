import type * as cheerio from 'cheerio';

function cleanTableCell(text: string): string {
  return text.replace(/\r/g, '').replace(/\n/g, ' ').trim().replace(/\\/g, '\\\\').replace(/\|/g, '\\|');
}

export function extractTable($: cheerio.CheerioAPI, table: cheerio.Cheerio<any>): string {
  const headers: string[] = [];
  table.find('thead th').each((_i, el) => {
    headers.push(cleanTableCell($(el as any).text()));
  });

  const rows: string[][] = [];
  const bodyRows = headers.length > 0 ? table.find('tbody tr') : table.find('tr');
  bodyRows.each((_i, tr) => {
    const row: string[] = [];
    $(tr as any)
      .find('th, td')
      .each((_j, cell) => {
        row.push(cleanTableCell($(cell as any).text()));
      });
    if (row.length > 0) rows.push(row);
  });

  if (headers.length === 0 && rows.length > 0) {
    headers.push(...(rows.shift() ?? []));
  }
  if (headers.length === 0) return '';

  let md = `| ${headers.join(' | ')} |\n`;
  md += `| ${headers.map(() => '---').join(' | ')} |\n`;
  for (const row of rows) {
    md += `| ${row.join(' | ')} |\n`;
  }

  return md;
}
