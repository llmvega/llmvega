const { chromium } = require(require.resolve('playwright', { paths: [process.cwd()] }));
const fs = require('fs');
const OUT = process.argv[2], BASE = 'http://127.0.0.1:13001';
const frames = []; let n = 0;
async function shot(p, ms) { const f = `${OUT}/f${String(n++).padStart(3, '0')}.png`; await p.screenshot({ path: f }); frames.push([f, ms]); }
(async () => {
  const b = await chromium.launch();
  const p = await b.newPage({ viewport: { width: 1280, height: 800 }, deviceScaleFactor: 1, colorScheme: 'light' });
  await p.goto(BASE + '/login');
  await p.getByLabel('Email').fill('alex.rivera@acme.example');
  await p.getByLabel('Password').fill('a long enough passphrase 42');
  await p.getByRole('button', { name: 'Sign in' }).click();
  await p.getByRole('heading', { name: 'Overview' }).waitFor();
  const go = async (path, heading) => { await p.goto(BASE + path); await p.getByRole('heading', { name: heading, exact: true }).first().waitFor(); await p.waitForLoadState('networkidle'); await p.waitForTimeout(900); };

  // 1. Usage: the top, the breakdown menu, then by team with the chart and a tooltip
  await go('/usage', 'Usage');
  await shot(p, 2000);
  await p.getByLabel('Broken down by').click(); await p.waitForTimeout(400); await shot(p, 1000);
  await p.getByRole('option', { name: 'Team', exact: true }).click();
  await p.waitForLoadState('networkidle'); await p.waitForTimeout(1200);
  await p.mouse.wheel(0, 260); await p.waitForTimeout(700);
  await shot(p, 1800);
  await p.mouse.move(1212, 470); await p.waitForTimeout(500);
  await shot(p, 2400);

  // 2. Request log, then a search of what was said
  await go('/logs', 'Request log');
  await shot(p, 2200);
  const box = p.getByPlaceholder('Text in the request or answer');
  await box.click();
  for (const ch of 'refund') { await box.press(ch === ' ' ? 'Space' : ch); await p.waitForTimeout(60); await shot(p, 110); }
  await box.press('Enter'); await p.waitForLoadState('networkidle'); await p.waitForTimeout(1200);
  await shot(p, 2400);

  // 3. Teams and keys
  await go('/teams', 'Teams'); await shot(p, 2000);
  await go('/keys', 'Keys'); await shot(p, 2200);
  fs.writeFileSync(`${OUT}/frames.json`, JSON.stringify(frames));
  await b.close();
  console.log('frames', frames.length);
})().catch(e => { console.error(e); process.exit(1); });
