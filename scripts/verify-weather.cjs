const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const ts = require('typescript');
const root = path.resolve(__dirname, '..');
const flush = () => new Promise(setImmediate);
const config = location => ({ enabled: true, location, api_url: 'https://wttr.in' });
const weather = city => ({ city, temperature: 12, description: '晴' });

function fixture() {
  const script = fs.readFileSync(path.join(root, 'src/components/Dashboard.vue'), 'utf8').match(/<script setup lang="ts">([\s\S]*?)<\/script>/)[1];
  const parsed = ts.createSourceFile('Dashboard.ts', script, ts.ScriptTarget.Latest, true);
  const names = ['loadWeather', 'saveWeatherConfig', 'testWeatherConfig'];
  const functions = parsed.statements.filter(node => ts.isFunctionDeclaration(node) && names.includes(node.name?.text));
  const ref = value => ({ value });
  const pending = [];
  const state = {
    weatherConfig: ref(config('旧城市')), savedWeatherConfig: ref(config('旧城市')), weatherInfo: ref(null),
    weatherError: ref(''), isWeatherLoading: ref(false), isSavingWeatherConfig: ref(false), isTestingWeatherConfig: ref(false),
    weatherConfigResult: ref({ success: false, message: '' }), weatherEpoch: 0, weatherRequest: null,
    invoke: (cmd, args) => new Promise((resolve, reject) => pending.push({ cmd, args, resolve, reject })),
    normalizeWeatherInfo: value => value, formatWeatherDisplay: value => value.city,
    errorMessage: String, delay: async () => {}, console,
  };
  const exports = {};
  vm.runInNewContext(ts.transpileModule(functions.map(node => node.getText(parsed)).join('\n') +
    '\nObject.assign(exports, {' + names.join(',') + '});', {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2021 },
  }).outputText, { exports, ...state });
  return { api: exports, state, pending };
}

test('保存新天气城市后，旧请求不显示旧城市，且保存一定触发新城市的强制刷新', async () => {
  const { api, state, pending } = fixture();
  const old = api.loadWeather();
  state.weatherConfig.value = config('新城市');
  const saving = api.saveWeatherConfig();
  pending.find(p => p.cmd === 'set_weather_config').resolve(config('新城市'));
  await flush();
  pending.find(p => p.cmd === 'get_weather').resolve(weather('旧城市'));
  await old; await flush();
  const refresh = pending.find(p => p.cmd === 'refresh_weather');
  assert.ok(refresh);
  assert.equal(state.weatherInfo.value, null);
  refresh.resolve(weather('新城市'));
  await saving;
  assert.equal(state.weatherInfo.value.city, '新城市');
  assert.equal(state.isSavingWeatherConfig.value, false);
});

test('天气关闭保存后，仍在运行的旧请求不能让天气重新出现', async () => {
  const { api, state, pending } = fixture();
  const old = api.loadWeather();
  state.weatherConfig.value = { ...config('旧城市'), enabled: false };
  const saving = api.saveWeatherConfig();
  pending.find(p => p.cmd === 'set_weather_config').resolve(state.weatherConfig.value);
  pending.find(p => p.cmd === 'get_weather').resolve(weather('旧城市'));
  await Promise.all([old, saving]);
  assert.equal(state.weatherInfo.value, null);
  assert.equal(state.isWeatherLoading.value, false);
});

test('测试未保存城市只更新测试结果，不替换首页实际天气', async () => {
  const { api, state, pending } = fixture();
  state.weatherInfo.value = weather('已保存城市');
  state.weatherConfig.value = config('候选城市');
  const testing = api.testWeatherConfig();
  pending[0].resolve(weather('候选城市'));
  await testing;
  assert.equal(state.weatherInfo.value.city, '已保存城市');
  assert.match(state.weatherConfigResult.value.message, /候选城市/);
});

test('保存期间继续编辑的设置不会被保存回执覆盖', async () => {
  const { api, state, pending } = fixture();
  state.weatherConfig.value = { ...config('先保存'), enabled: false };
  const saving = api.saveWeatherConfig();
  state.weatherConfig.value = config('正在编辑');
  pending[0].resolve({ ...config('先保存'), enabled: false });
  await saving;
  assert.equal(state.weatherConfig.value.location, '正在编辑');
  assert.equal(state.savedWeatherConfig.value.location, '先保存');
});

test('保存天气设置后迟到的接口测试不能覆盖保存成功提示', async () => {
  const { api, state, pending } = fixture();
  const testing = api.testWeatherConfig();
  state.weatherConfig.value = { ...config('停用'), enabled: false };
  const saving = api.saveWeatherConfig();
  pending.find(p => p.cmd === 'set_weather_config').resolve(state.weatherConfig.value);
  await saving;
  pending.find(p => p.cmd === 'test_weather_config').reject(Error('旧测试失败'));
  await testing;
  assert.equal(state.weatherConfigResult.value.message, '天气设置已保存。');
  assert.equal(state.weatherConfigResult.value.success, true);
});

test('并发天气读取合用请求，未保存的停用勾选不影响实际天气', async () => {
  const { api, state, pending } = fixture();
  state.weatherConfig.value = { ...config('旧城市'), enabled: false };
  const first = api.loadWeather();
  const second = api.loadWeather();
  assert.equal(pending.length, 1);
  pending[0].resolve(weather('旧城市'));
  await Promise.all([first, second]);
  assert.equal(state.weatherInfo.value.city, '旧城市');
});
