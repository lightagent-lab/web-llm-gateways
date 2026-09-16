function parse(body) {
  let response = null, lastPath = null, lastOp = 'SET', closed = false;
  for (const frame of body.replace(/\r\n/g, '\n').split('\n\n')) {
    let event = '', data = [];
    for (const line of frame.split('\n')) {
      if (line.startsWith('event:')) event = line.slice(6).trim();
      if (line.startsWith('data:')) data.push(line.slice(5).trimStart());
    }
    if (!data.length) continue;
    const patch = JSON.parse(data.join('\n'));
    if (event === 'close') { closed = true; continue; }
    if (event) continue;
    if (patch.v?.response) { response = structuredClone(patch.v.response); continue; }
    if (!response) throw new Error('Missing initial response');
    lastPath = patch.p ?? lastPath;
    lastOp = patch.o ?? lastOp;
    apply({response}, lastPath, lastOp, patch.v);
  }
  if (!closed || response?.status !== 'FINISHED') throw new Error('Incomplete upstream response');
  const text = (response.fragments || []).filter(f => f.type === 'RESPONSE')
    .map(f => f.content || '').join('');
  if (!text) throw new Error('No text answer returned');
  return text;
}

function apply(root, pointer, op, value) {
  if (!pointer) throw new Error('Missing patch path');
  const parts = pointer.split('/');
  let parent = root;
  for (const part of parts.slice(0, -1)) {
    const key = Array.isArray(parent) && part === '-1' ? parent.length - 1 : part;
    parent = parent[key];
    if (parent == null) throw new Error('Unknown patch path');
  }
  const end = parts.at(-1);
  const key = Array.isArray(parent) && end === '-1' ? parent.length - 1 : end;
  if (op === 'SET') parent[key] = value;
  else if (op === 'APPEND') {
    if (Array.isArray(parent[key]) && Array.isArray(value)) parent[key].push(...value);
    else if (typeof parent[key] === 'string' && typeof value === 'string') parent[key] += value;
    else throw new Error('Unsupported append');
  } else if (op === 'BATCH' && Array.isArray(value)) {
    for (const patch of value) apply(parent[key], patch.p, patch.o || 'SET', patch.v);
  } else throw new Error('Unknown patch operation');
}

function promptFrom(request) {
  if (request.model && request.model !== 'deepseek-web') throw new Error('Unknown model');
  if (request.tools?.length || request.functions?.length) throw new Error('Tool calling is not implemented');
  if (!Array.isArray(request.messages) || !request.messages.length) throw new Error('messages required');
  if (request.messages.at(-1).role !== 'user') throw new Error('Last message must be user');
  for (const msg of request.messages) {
    if (!['system', 'developer', 'user', 'assistant'].includes(msg.role) ||
        typeof msg.content !== 'string') throw new Error('Only text messages supported');
  }
  if (request.messages.length === 1) return request.messages[0].content;
  // The web UI has no native role API; explicit transcript is an approximation.
  return 'Continue the following conversation. Reply to the last user message.\n' +
    JSON.stringify(request.messages);
}
module.exports = {parse, promptFrom};
