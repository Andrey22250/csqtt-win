const { chromium } = require('../../../.tools/ui-tests/node_modules/playwright');
const assert = require('node:assert/strict');
const { pathToFileURL } = require('node:url');
const path = require('node:path');

(async () => {
  const browser = await chromium.launch({ channel: 'msedge', headless: true });
  const results = [];
  try {
    const page = await browser.newPage({ viewport: { width: 520, height: 860 } });
    const errors = [];
    page.on('pageerror', e => errors.push(e.message));
    await page.goto(pathToFileURL(path.resolve(__dirname, '../../../windows/csqtt-cli/gui/index.html')).href);
    await page.waitForFunction(() => window.App && App.state.settings && window.Dialogs);

    // Stub runSelf & openUrl to observe exact calls from the VK login dialog.
    await page.evaluate(() => {
      window.__vkCalls = { openUrls: [], procs: [], killed: 0 };
      let nextProcId = 1;
      window.csqtt.openUrl = function (url) {
        window.__vkCalls.openUrls.push(url);
        return Promise.resolve();
      };
      window.csqtt.runSelf = function (args, opts) {
        const procId = nextProcId++;
        const rec = { id: procId, args: args.slice(), killed: false };
        window.__vkCalls.procs.push(rec);
        let resolveDone;
        const done = new Promise(resolve => { resolveDone = resolve; });
        rec.finish = (code, out) => {
          if (out && opts && opts.onOutput) opts.onOutput(out);
          resolveDone({ code });
        };
        if (args[0] === 'vk-login' && args[1] === '--token') {
          setTimeout(() => {
            if (args[2] && args[2].includes('access_token=')) {
              window.App.saveSettings(s => { s.profiles[0].vk_access_token_user_id = '12345678'; })
                .then(() => rec.finish(0, '12345678\n'));
            } else {
              rec.finish(1, 'В вставленной ссылке нет access_token\n');
            }
          }, 20);
        }
        if (args[0] === 'vk-logout') {
          window.App.saveSettings(s => { s.profiles[0].vk_access_token_user_id = ''; })
            .then(() => rec.finish(0));
        }
        return {
          proc: Promise.resolve(procId),
          done,
          input: () => Promise.resolve(),
          kill: () => {
            rec.killed = true;
            window.__vkCalls.killed += 1;
            return Promise.resolve();
          }
        };
      };
    });

    // 1. Open dialog -> starts auto vk-login
    await page.evaluate(() => Dialogs.showVkLoginDialog());
    await page.getByRole('button', { name: 'Автоматически', exact: true }).waitFor({ state: 'visible' });
    await page.getByRole('button', { name: 'Свой браузер', exact: true }).waitFor({ state: 'visible' });
    const afterOpen = await page.evaluate(() => window.__vkCalls.procs.map(p => p.args));
    assert.deepEqual(afterOpen, [['vk-login']]);
    results.push('VK dialog opens on Auto mode and launches vk-login');

    // 2. Switch to "Свой браузер" -> kills running auto vk-login
    await page.getByRole('button', { name: 'Свой браузер', exact: true }).click();
    const killedAfterSwitch = await page.evaluate(() => window.__vkCalls.killed);
    assert.equal(killedAfterSwitch, 1);

    // 3. Click "Открыть VK в моём браузере" -> opens desktop oauth.vk.ru URL
    await page.getByRole('button', { name: 'Открыть VK в моём браузере', exact: true }).click();
    const openedUrls = await page.evaluate(() => window.__vkCalls.openUrls);
    assert.equal(openedUrls.length, 1);
    assert.match(openedUrls[0], /^https:\/\/oauth\.vk\.ru\/authorize\?.*client_id=7793118.*display=page/);
    results.push('Switching to manual mode kills auto process and opens oauth.vk.ru desktop URL');

    // 4. Empty submission shows inline error without spawning vk-login --token
    await page.getByRole('button', { name: 'Сохранить токен', exact: true }).click();
    const procCountAfterEmpty = await page.evaluate(() => window.__vkCalls.procs.length);
    assert.equal(procCountAfterEmpty, 1);
    assert.equal(await page.getByText('Вставьте ссылку blank.html#access_token=... или токен VK.').isVisible(), true);

    // 5. Invalid URL shows backend error
    const input = page.locator('textarea.m3-field-input');
    await input.fill('https://vk.com/feed');
    await page.getByRole('button', { name: 'Сохранить токен', exact: true }).click();
    await page.getByText('В вставленной ссылке нет access_token').waitFor({ state: 'visible' });

    // 6. Valid blank.html#access_token=... URL succeeds and shows user ID
    await input.fill('https://oauth.vk.ru/blank.html#access_token=vk1.a.test_tok_12345&expires_in=86400&user_id=12345678');
    await page.getByRole('button', { name: 'Сохранить токен', exact: true }).click();
    await page.getByText('Авторизация успешна ✓').waitFor({ state: 'visible' });
    await page.getByText('Пользователь ID: 12345678').waitFor({ state: 'visible' });
    await page.getByRole('button', { name: 'Готово', exact: true }).click();
    await page.waitForSelector('.dialog-overlay', { state: 'detached' });
    results.push('Manual mode validates input, handles errors, and saves valid blank.html redirect URL');

    // 7. Auto mode error handling + retry button + layout overflow check
    await page.evaluate(() => Dialogs.showVkLoginDialog());
    await page.evaluate(() => {
      const last = window.__vkCalls.procs[window.__vkCalls.procs.length - 1];
      last.finish(1, 'Авторизация отменена пользователем\n');
    });
    await page.getByText('Авторизация не завершена').waitFor({ state: 'visible' });
    await page.getByRole('button', { name: 'Повторить', exact: true }).waitFor({ state: 'visible' });
    const overflow = await page.evaluate(() => Array.from(document.querySelectorAll('.dialog-card,.dialog-content'))
      .some(el => el.scrollWidth > el.clientWidth + 1));
    assert.equal(overflow, false);
    await page.locator('.dialog-actions').getByRole('button', { name: 'Закрыть', exact: true }).click();
    await page.waitForSelector('.dialog-overlay', { state: 'detached' });
    results.push('Auto mode surfaces errors with Retry action and has no horizontal overflow');

    // 8. Tunnel credential dropdown has exactly the supported options.
    await page.locator('#nav-bar').getByRole('button', { name: 'Туннель', exact: true }).click();
    await page.waitForTimeout(80);
    await page.evaluate(() => {
      const visibleFields = Array.from(document.querySelectorAll('.m3-dropdown')).filter(el => el.offsetParent !== null);
      const cred = visibleFields.find(el => el.textContent && el.textContent.includes('Режим кредов'));
      if (cred) {
        const trigger = cred.querySelector('.m3-dropdown-trigger');
        if (trigger) trigger.click();
      }
    });
    await page.locator('.dialog-card').waitFor({ state: 'visible' });
    const credLabels = await page.evaluate(() =>
      Array.from(document.querySelectorAll('.dialog-card .dialog-content span.body-medium, .dialog-card .dialog-content button'))
        .map(el => el.textContent.trim())
        .filter(Boolean)
    );
    assert.deepEqual(credLabels, ['Капча', 'Авто', 'Авто ВК']);
    assert.equal(credLabels.includes('Звонки (VK Calls)'), false);
    await page.keyboard.press('Escape');
    await page.waitForSelector('.dialog-overlay', { state: 'detached' });
    results.push('Tunnel credential dropdown contains only Капча, Авто, and Авто ВК');

    const loginButton = page.locator('#app-content button:visible', { hasText: /^Вход VK$/ });
    const activeButton = page.locator('#app-content button:visible', { hasText: /^Сессия VK активна$/ });
    await page.evaluate(() => App.saveSettings(s => {
      s.profiles[0].vk_hash_mode = 'auto_api';
      s.profiles[0].vk_access_token_user_id = '';
    }));
    await page.waitForTimeout(50);
    await loginButton.waitFor({ state: 'visible' });
    await page.locator('#nav-bar').getByRole('button', { name: 'Подкл.', exact: true }).click();
    await loginButton.waitFor({ state: 'visible' });
    await page.evaluate(() => App.saveSettings(s => { s.profiles[0].vk_access_token_user_id = '12345678'; }));
    await page.waitForTimeout(50);
    await activeButton.waitFor({ state: 'visible' });
    await page.locator('#nav-bar').getByRole('button', { name: 'Туннель', exact: true }).click();
    await activeButton.waitFor({ state: 'visible' });

    // Switch hash modes via settings and verify VK session ID is preserved.
    for (const mode of ['manual', 'auto_js', 'auto_api']) {
      await page.evaluate(m => App.saveSettings(s => { s.profiles[0].vk_hash_mode = m; }), mode);
      await page.waitForTimeout(40);
    }
    assert.equal(await page.evaluate(() => App.profile().vk_access_token_user_id), '12345678');
    await activeButton.waitFor({ state: 'visible' });
    results.push('VK session buttons follow saved state and hash-mode changes preserve the user ID');

    await activeButton.click();
    await page.locator('.dialog-card').getByText('Аккаунт VK', { exact: true }).waitFor({ state: 'visible' });
    await page.locator('.dialog-card').getByText('ID пользователя: 12345678', { exact: true }).waitFor({ state: 'visible' });
    await page.locator('.dialog-actions').getByRole('button', { name: 'Выйти', exact: true }).waitFor({ state: 'visible' });
    await page.locator('.dialog-actions').getByRole('button', { name: 'Сменить аккаунт', exact: true }).waitFor({ state: 'visible' });
    await page.locator('.dialog-actions').getByRole('button', { name: 'Закрыть', exact: true }).click();
    await page.waitForSelector('.dialog-overlay', { state: 'detached' });
    results.push('VK account dialog shows ID and account actions');

    await page.evaluate(() => App.saveSettings(s => { s.profiles[0].vk_access_token_user_id = 'active'; }));
    await page.waitForTimeout(40);
    await page.evaluate(() => Dialogs.showVkAccountDialog());
    await page.locator('.dialog-card').getByText('Сессия VK активна', { exact: true }).waitFor({ state: 'visible' });
    assert.equal(await page.locator('.dialog-card').getByText('ID пользователя: active', { exact: true }).count(), 0);
    await page.locator('.dialog-actions').getByRole('button', { name: 'Закрыть', exact: true }).click();
    await page.waitForSelector('.dialog-overlay', { state: 'detached' });
    results.push('Sentinel session ID displays the generic active label');

    await page.evaluate(() => App.saveSettings(s => { s.profiles[0].vk_access_token_user_id = '12345678'; }));
    await page.waitForTimeout(40);
    await activeButton.click();
    await page.locator('.dialog-actions').getByRole('button', { name: 'Выйти', exact: true }).click();
    await page.locator('.dialog-actions').getByRole('button', { name: 'Выйти', exact: true }).last().click();
    await page.waitForFunction(() => App.profile().vk_access_token_user_id === '');
    assert.equal(await page.evaluate(() => window.__vkCalls.procs.some(p => p.args[0] === 'vk-logout')), true);
    await loginButton.waitFor({ state: 'visible' });
    results.push('Confirmed logout runs vk-logout and restores the login button');

    assert.deepEqual(errors, []);
    console.log(results.join('\n'));
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
