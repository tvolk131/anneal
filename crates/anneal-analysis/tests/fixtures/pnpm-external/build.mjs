import { readFileSync, writeFileSync } from 'node:fs';
import { remark } from 'remark';

const { version } = JSON.parse(readFileSync('node_modules/remark/package.json', 'utf8'));
const document = remark().processSync(readFileSync('source.md', 'utf8'));
writeFileSync('formatted.md', `<!-- remark@${version} -->\n${document}`);
