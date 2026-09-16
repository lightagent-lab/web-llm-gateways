const {test} = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const {splitEnvelopes, parseStream, promptFrom, textFromResponse} = require('./protocol.cjs');

/** 构造一个 Connect 流帧：5 字节信封头 + JSON 载荷。 */
function frame(value, flags = 0) {
  const body = Buffer.from(JSON.stringify(value), 'utf8');
  const header = Buffer.alloc(5);
  header.writeUInt8(flags, 0);
  header.writeUInt32BE(body.length, 1);
  return Buffer.concat([header, body]);
}

const END_STREAM = 0x02;

test('splits envelopes and keeps the partial tail', () => {
  const stream = Buffer.concat([frame({block: {text: {content: 'A'}}}), Buffer.from([0, 0])]);
  const {frames, rest} = splitEnvelopes(stream);
  assert.equal(frames.length, 1);
  assert.equal(rest.length, 2);
});

test('concatenates text blocks and drops thinking', () => {
  const stream = Buffer.concat([
    frame({block: {text: {content: 'O'}}}),
    frame({block: {think: {content: 'private reasoning'}}}),
    frame({block: {text: {content: 'K'}}}),
    frame({}, END_STREAM),
  ]);
  const result = parseStream(stream);
  assert.equal(result.text, 'OK');
  assert.ok(!result.text.includes('private'));
});

test('reads blocks from a full message payload', () => {
  const stream = Buffer.concat([
    frame({message: {blocks: [{text: {content: 'HI'}}, {think: {content: 'x'}}]}}),
    frame({}, END_STREAM),
  ]);
  assert.equal(parseStream(stream).text, 'HI');
});

test('rejects an incomplete frame', () => {
  const stream = Buffer.concat([frame({block: {text: {content: 'A'}}}), Buffer.from([0, 0, 0])]);
  assert.throws(() => parseStream(stream), /Incomplete Connect frame/);
});

test('tolerates a truncated tail when polling mid-stream', () => {
  const stream = Buffer.concat([frame({block: {text: {content: 'A'}}}), Buffer.from([0, 0, 0])]);
  const result = parseStream(stream, {tolerateTruncatedTail: true});
  assert.equal(result.text, 'A');
  assert.equal(result.truncated, true);
});

test('reports pending instead of echoing the prompt', () => {
  // 只到用户消息、助手文本还没到达的状态。
  const stream = Buffer.concat([
    frame({op: 'set', message: {id: 'u1', role: 'user',
      blocks: [{text: {content: '1+1=?'}}]}}),
    frame({op: 'set', message: {id: 'a1', role: 'assistant'}}),
  ]);
  const result = parseStream(stream, {tolerateTruncatedTail: true});
  assert.equal(result.text, '');
  assert.equal(result.pending, true);
});

test('surfaces upstream error trailers', () => {
  const stream = Buffer.concat([frame({error: {message: 'quota exceeded'}}), frame({}, END_STREAM)]);
  assert.throws(() => parseStream(stream), /quota exceeded/);
});

test('rejects compressed frames', () => {
  const stream = frame({block: {text: {content: 'A'}}}, 0x01);
  assert.throws(() => parseStream(stream), /Compressed/);
});

test('rejects empty payloads', () => {
  assert.throws(() => parseStream(frame({}, END_STREAM)), /No text answer returned/);
});

test('validates chat completions input', () => {
  assert.equal(promptFrom({messages: [{role: 'user', content: 'hi'}]}, 'kimi-web'), 'hi');
  assert.throws(() => promptFrom({model: 'x', messages: [{role: 'user', content: 'hi'}]}, 'kimi-web'));
  assert.throws(() => promptFrom({tools: [{}], messages: []}, 'kimi-web'));
  assert.throws(() => promptFrom({messages: [{role: 'user', content: [{type: 'image_url'}]}]}, 'kimi-web'));
});

test('preserves supplied conversation text', () => {
  const text = promptFrom({
    messages: [{role: 'system', content: 'RULE'}, {role: 'user', content: 'HI'}],
  }, 'kimi-web');
  assert.ok(text.includes('RULE') && text.includes('HI'));
});

test('extracts only final text from a block', () => {
  assert.deepEqual(textFromResponse({block: {think: {content: 't'}}}), {text: '', think: 't'});
  assert.deepEqual(textFromResponse({block: {text: {content: 'x'}}}), {text: 'x', think: ''});
});

test('honours set and append operators on the same block', () => {
  const stream = Buffer.concat([
    frame({op: 1, block: {id: 'b1', message_id: 'm1', text: {content: 'he'}}}),
    frame({op: 2, block: {id: 'b1', message_id: 'm1', text: {content: 'llo'}}}),
    frame({op: 1, block: {id: 'b2', message_id: 'm1', text: {content: '!'}}}),
    frame({}, END_STREAM),
  ]);
  assert.equal(parseStream(stream).text, 'hello!');
});

test('drops echoed user messages when roles are known', () => {
  const stream = Buffer.concat([
    frame({message: {id: 'u1', role: 2}}),
    frame({op: 1, block: {id: 'ub', message_id: 'u1', text: {content: '只回复 OK'}}}),
    frame({message: {id: 'a1', role: 3}}),
    frame({op: 1, block: {id: 'ab', message_id: 'a1', text: {content: 'OK'}}}),
    frame({}, END_STREAM),
  ]);
  assert.equal(parseStream(stream).text, 'OK');
});

test('falls back to all text when role is unknown', () => {
  const stream = Buffer.concat([
    frame({op: 1, block: {id: 'b1', text: {content: 'A'}}}),
    frame({op: 2, block: {id: 'b1', text: {content: 'B'}}}),
    frame({}, END_STREAM),
  ]);
  assert.equal(parseStream(stream).text, 'AB');
});

// 以下用例复刻真实响应的帧序列与字段命名（camelCase、字符串 op）。
function liveFrames(answer = 'OK', prompt = '只回复 OK') {
  return Buffer.concat([
    frame({heartbeat: {}}),
    frame({op: 'set', eventOffset: 1, chat: {id: 'c1', name: '新对话'}}),
    frame({op: 'set', mask: 'chat', eventOffset: 2, chat: {id: 'c1'}}),
    frame({op: 'set', eventOffset: 3, message: {id: 'sys1', role: 'system',
      status: 'MESSAGE_STATUS_COMPLETED', scenario: 'SCENARIO_CHAT'}}),
    frame({op: 'set', mask: 'message', eventOffset: 4, message: {id: 'u1', parentId: 'sys1',
      role: 'user', status: 'MESSAGE_STATUS_COMPLETED',
      blocks: [{messageId: '', text: {content: prompt}}]}}),
    frame({op: 'set', mask: 'message', eventOffset: 5, message: {id: 'a1', parentId: 'u1',
      role: 'assistant', status: 'MESSAGE_STATUS_GENERATING'}}),
    frame({eventOffset: 6, heartbeat: {}}),
    frame({op: 'set', mask: 'chat', eventOffset: 6, chat: {id: 'c1'}}),
    // 流式块帧不带 messageId，需归属到最近的 assistant 消息。
    frame({op: 'set', mask: 'block.text', eventOffset: 7,
      block: {id: '1', parentId: '', text: {content: answer}}}),
    frame({op: 'set', mask: 'message', eventOffset: 8, message: {id: 'a1'}}),
    frame({eventOffset: 9, done: {}}),
    frame({}),
  ]);
}

test('parses a real-shaped stream and drops the echoed prompt', () => {
  const result = parseStream(liveFrames('OK', '只回复 OK'));
  assert.equal(result.text, 'OK');
  assert.ok(!result.text.includes('只回复'));
});

test('handles a different prompt and answer', () => {
  const result = parseStream(liveFrames('1+1=2', '1+1=?'));
  assert.equal(result.text, '1+1=2');
});

test('accumulates appended deltas across frames', () => {
  const stream = Buffer.concat([
    frame({op: 'set', message: {id: 'a1', role: 'assistant'}}),
    frame({op: 'set', block: {id: '1', text: {content: 'He'}}}),
    frame({op: 'append', block: {id: '1', text: {content: 'llo'}}}),
    frame({eventOffset: 3, done: {}}),
  ]);
  assert.equal(parseStream(stream).text, 'Hello');
});

test('captured live response', {skip: !fs.existsSync('live-capture.bin')}, () => {
  const raw = fs.readFileSync('live-capture.bin');
  assert.ok(parseStream(raw).text.includes('KIMI_PROXY_OK'));
});
