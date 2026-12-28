import * as fs from 'node:fs';
import * as path from 'node:path';
import * as cheerio from 'cheerio';
import { extractTable } from './doc-extract-utils.js';

const HTML_PATH = path.resolve('docs/api-extract.html');
const OUTPUT_PATH = path.resolve('docs/API_REFERENCE.md');

function extractJson($: cheerio.CheerioAPI, codeBlock: cheerio.Cheerio<any>): string {
  let jsonText = '';
  codeBlock.find('.token-line').each((_i, el) => {
    jsonText += `${$(el as any)
      .text()
      .trim()}\n`;
  });

  if (!jsonText) {
    jsonText = codeBlock.text().trim();
  }

  try {
    return JSON.stringify(JSON.parse(jsonText), null, 2);
  } catch (_e) {
    return jsonText.trim();
  }
}

async function run() {
  if (!fs.existsSync(HTML_PATH)) {
    console.error(`Error: ${HTML_PATH} not found.`);
    process.exit(1);
  }

  const html = fs.readFileSync(HTML_PATH, 'utf-8');
  const $ = cheerio.load(html);

  let markdown = '# API Reference\n\n';
  markdown += '> This document is a compact version of the API documentation extracted from the local HTML dump.\n\n';

  $('h2.anchor').each((_i, el) => {
    const $el = $(el as any);
    const name = $el.text().replaceAll('\u200b', '').trim();
    markdown += `## ${name}\n\n`;

    const $blockquote = $el.next('blockquote');
    if ($blockquote.length) {
      markdown += `> ${$blockquote.text().trim()}\n\n`;
    }

    let curr = $el.next();
    const seenContent = new Set<string>();

    const recordJsonBlock = (block: cheerio.Cheerio<any>) => {
      const json = extractJson($, block);
      const codeBlock = `\`\`\`json\n${json}\n\`\`\`\n\n`;
      if (!seenContent.has(codeBlock)) {
        markdown += codeBlock;
        seenContent.add(codeBlock);
      }
    };

    const recordTableBlock = (block: cheerio.Cheerio<any>) => {
      const tableMd = extractTable($, block);
      if (tableMd && !seenContent.has(tableMd)) {
        markdown += `${tableMd}\n\n`;
        seenContent.add(tableMd);
      }
    };

    while (curr.length && !curr.is('h2')) {
      const text = curr.text().trim().toLowerCase();

      if (curr.is('p')) {
        if (text === 'request') {
          markdown += '### Request\n\n';
        } else if (text === 'response') {
          markdown += '### Response\n\n';
        } else if (text) {
          const pText = curr.text().trim();
          if (!seenContent.has(pText)) {
            markdown += `${pText}\n\n`;
            seenContent.add(pText);
          }
        }
      } else if (curr.hasClass('language-json')) {
        recordJsonBlock(curr);
      } else if (curr.is('table')) {
        recordTableBlock(curr);
      }

      if (curr.is('div')) {
        curr.find('.language-json').each((_j, node) => {
          recordJsonBlock($(node));
        });
        curr.find('table').each((_j, node) => {
          recordTableBlock($(node));
        });
      }

      curr = curr.next();
    }
  });

  fs.writeFileSync(OUTPUT_PATH, markdown);
  console.log(`Successfully extracted API documentation to ${OUTPUT_PATH}`);
}

run().catch((err) => {
  console.error(err);
  process.exit(1);
});
