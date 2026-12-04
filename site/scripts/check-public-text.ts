import { createHash } from 'node:crypto';
import { readdirSync, readFileSync } from 'node:fs';
import { join, relative, resolve, sep } from 'node:path';
import { pathToFileURL } from 'node:url';

// Match only whole, case-sensitive words. Lowercase public package identifiers
// and the public product abbreviation AFT (Agent Foundational Toolkit) are not restricted.
// Store SHA-256 digests so the checker does not publish the names it rejects.
const seatNameHashes = new Set([
  '052af92d85e7c5aa479986473b872c1a9b1e46170274735eb7b720e08ef333b8',
  '0b19a2b47d538279bd045ae47a3cc33ef731716e947b0856246c3129f3242989',
  '0dd9f68b8a194301ca5057c902b1a41f4027b2d011ce94da2915f0725309f1af',
  '156224076127cfe4c45cb0bfff3e3ff2689576080dff9e272d3bffc654b9ed9a',
  '1fb5f79e9e3d8ed93d9b755617f0e0c8788c62728ed26c08d8b6c4ae1e08d345',
  '2b7d8356b90dab5fc74d74565b633f00f439f624551de3248c4203c4429b4f3c',
  '3508c844c4ae6520857a1b52707988a253ee4718a6dfda670f3bbb9e9e0b868f',
  '45bc0bad18824b5b347717a809582350a4b2695bea3152ab631edec34ca87404',
  '47af5dc2da714745e7cc1a1102d9ac8e38dc262b9b9a764ce7607611b14e4697',
  '487928e204abbe4107c982a0c81955e72ec028238740bfbbe6d58efa456e60d1',
  '54e31b4aacc9a63681d02615f8dd650b3b2d8ea9f6d25c0f8452c951349f78f8',
  '5efe433a9839829edbae727a4488edf71c1e44786d829aad1a7bf30e9934acd6',
  '769a4f2eee459be81c4c4b31dbc23600facd7de3961d744ebc8914c5af84c0e0',
  '78122e7292652c7394b2bdcdae8124a7d24b905a8290ae68c25598e58cc03e45',
  '81a0d1d050a0dd15d77b6fa990137fac47320c856e72283bfeca8fb9683a9fc4',
  '8e91c21fb74c950ebfdcdead60f1470b0b0183f62eb5d477d440305854e28f25',
  '936b361ac6b4b6d6639b0c7de2051c0233490e9f19e15c80535b6c37792609d1',
  '9598f35f34345e32ac11be2777f3a5ebedb71b97d283b25c4ac84ad0b3456a57',
  'a0f2a0a3b81fc9cd473a2d1976250146fe3a36bc5720237116cddaaf3e161274',
  'a8d2d2de201b2caeaa1b01d859a2d940c8a33f52cab7d87a5cec97b9d7260302',
  'ade1a0c18ce8b06148282be2cde3940704c86b77087779828c48b14ba43f7f7b',
  'c386b17848a37320f4d7db93d9e08e39e2770757839908e77bb7674f7231b37a',
  'c426f525b2f1ce0ea5b2435cef025fbf4ca789ef785874b93381962479979fd3',
  'c56db77c02dbb528005de53524f2b664002cc0187300a5549dc64d6dbfc98b61',
  'c6e52a449ced24baa00efb0af5311ca6e99871ab6ec87cad4d557ae19cc1f657',
  'ca34ab5c748c6607c7ca4a826b44c5bdc1c48e8c3b10987890a1944eafa8eedf',
  'cd5e29f9c43a2c761cf7776d9b7f7fa115c474526e4a72a27907a3faeea74d29',
  'f2ed9d11b010a47d100de81a7b76e5228d36b333970114c78b6f32ae6d8e4dc5',
]);
const root = resolve(import.meta.dirname, '../..');

export function checkPublicText(folder: 'docs/site' | 'site/content/docs') {
  const tree = join(root, folder);
  for (const entry of readdirSync(tree, { recursive: true, withFileTypes: true })) {
    if (entry.isDirectory()) continue;
    const file = join(entry.parentPath, entry.name);
    const path = relative(tree, file).split(sep).join('/');
    if (!entry.isFile()) throw new Error(`${folder}/${path}: expected a regular file`);
    for (const [token] of readFileSync(file, 'utf8').matchAll(/\b[A-Z0-9]{2,8}\b/g)) {
      if (!seatNameHashes.has(createHash('sha256').update(token).digest('hex'))) continue;
      const module = folder === 'site/content/docs' && /^modules\/([^/]+)\.md$/.exec(path)?.[1];
      throw new Error(`${module ? `module ${module}: ` : ''}${folder}/${path}: forbidden seat-name token ${token}`);
    }
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  checkPublicText('docs/site');
  checkPublicText('site/content/docs');
}
