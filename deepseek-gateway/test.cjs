const {test} = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const {parse, promptFrom} = require('./protocol.cjs');
const frame = p => `data: ${JSON.stringify(p)}\n\n`;
const initial = frame({v:{response:{status:'WIP',fragments:[{type:'THINK',content:'private reasoning'}]}}});
const answer = frame({p:'response/fragments',o:'APPEND',v:[{type:'RESPONSE',content:'O'}]}) +
  frame({p:'response/fragments/-1/content',v:'K'});
const end = frame({p:'response/status',o:'SET',v:'FINISHED'}) + 'event: close\ndata: {}\n\n';
test('filters reasoning and inherits APPEND', () => assert.equal(parse(initial + answer + end), 'OK'));
test('rejects truncated stream', () => assert.throws(() => parse(initial + answer)));
test('rejects unknown operation', () => assert.throws(() => parse(initial+frame({p:'response',o:'BAD',v:0}))));
test('validates text and tools', () => {
  assert.equal(promptFrom({messages:[{role:'user',content:'hi'}]}),'hi');
  assert.throws(() => promptFrom({tools:[{}],messages:[]}));
  assert.throws(() => promptFrom({messages:[{role:'user',content:[{type:'image_url'}]}]}));
});
test('preserves supplied conversation text', () => {
  const text=promptFrom({messages:[{role:'system',content:'RULE'},{role:'user',content:'HI'}]});
  assert.ok(text.includes('RULE') && text.includes('HI'));
});
test('captured real response', {skip:!fs.existsSync('live-capture.json')}, () => {
  const capture=JSON.parse(fs.readFileSync('live-capture.json','utf8'));
  assert.equal(parse(capture.find(r=>r.path==='/api/v0/chat/completion').body),'DEEPSEEK_PROXY_OK');
});
