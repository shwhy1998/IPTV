import { spawnSync } from 'node:child_process';
import { chmod, copyFile, mkdir, mkdtemp, open, readFile, readdir, rm, writeFile } from 'node:fs/promises';
import { basename, join, resolve } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const version = process.argv[2] ?? '1.0.0';
if (!/^\d+\.\d+\.\d+$/.test(version)) throw new Error('Expected a version such as 1.0.0');
const fnpack = process.env.FNPACK || 'fnpack';
const output = resolve(root, 'dist');
const binaries = resolve(process.env.IPTV_BINARIES || join(root, 'target', 'fnos'));
const executables = [['iptv-manager-x86_64', 62], ['iptv-manager-aarch64', 183]];

function run(command, args, cwd) {
  const result = spawnSync(command, args, { cwd, stdio: 'inherit' });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`${basename(command)} failed with exit code ${result.status}`);
}

for (const [name, machine] of executables) {
  const file = await open(join(binaries, name), 'r');
  try {
    const header = Buffer.alloc(20);
    const { bytesRead } = await file.read(header);
    if (bytesRead !== header.length || header.subarray(0, 6).toString('hex') !== '7f454c460201' ||
        header.readUInt16LE(18) !== machine) {
      throw new Error(`${name} is not a Linux ELF executable for the expected architecture`);
    }
  } finally {
    await file.close();
  }
}

const stage = await mkdtemp(join(tmpdir(), 'iptv-fpk-'));
try {
  run(fnpack, ['create', 'iptv-manager'], stage);
  const pkg = join(stage, 'iptv-manager');
  const app = join(pkg, 'app');
  const copy = (source, target) => copyFile(join(root, 'fnos', source), join(pkg, target));
  const manifest = await readFile(join(root, 'fnos', 'manifest'), 'utf8');
  await writeFile(join(pkg, 'manifest'), manifest.replace(/^version=.*$/m, 'version=' + version));
  await Promise.all([
    copy('main', 'cmd/main'),
    copy('privilege.json', 'config/privilege'),
    copy('resource.json', 'config/resource'),
    copy('ui-config.json', 'app/ui/config'),
    copy('icon-64.png', 'ICON.PNG'),
    copy('icon-256.png', 'ICON_256.PNG'),
    copy('icon-64.png', 'app/ui/images/icon_64.png'),
    copy('icon-256.png', 'app/ui/images/icon_256.png')
  ]);
  for (const script of await readdir(join(pkg, 'cmd'))) await chmod(join(pkg, 'cmd', script), 0o755);
  for (const [name] of executables) {
    await copyFile(join(binaries, name), join(app, name));
    await chmod(join(app, name), 0o755);
  }

  run(fnpack, ['build'], pkg);
  const packages = (await readdir(pkg)).filter(name => name.endsWith('.fpk'));
  if (packages.length !== 1) throw new Error('Expected one FPK from fnpack');
  await mkdir(output, { recursive: true });
  const target = join(output, `IPTV-${version}-fnOS.fpk`);
  await copyFile(join(pkg, packages[0]), target);
  console.log(target);
} finally {
  await rm(stage, { recursive: true, force: true });
}
