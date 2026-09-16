const crypto = require('node:crypto');
const {promptFrom} = require('./protocol.cjs');

function responsesPrompt(input) {
  if (!input || typeof input !== 'object') throw new Error('JSON object required');
  if (input.previous_response_id || input.conversation || input.background || input.store === true)
    throw new Error('Stateful responses, storage and background mode are not supported');
  if (input.text?.format && input.text.format.type !== 'text')
    throw new Error('Only plain text output is supported');
  if (input.stream !== undefined && typeof input.stream !== 'boolean')
    throw new Error('stream must be boolean');
  const items = typeof input.input === 'string'
    ? [{role:'user', content:input.input}] : input.input;
  if (!Array.isArray(items)) throw new Error('input must be text or message array');
  const messages = [];
  if (input.instructions !== undefined && input.instructions !== null) {
    if (typeof input.instructions !== 'string') throw new Error('instructions must be text');
    messages.push({role:'system', content:input.instructions});
  }
  for (const item of items) {
    if (!item || (item.type && item.type !== 'message')) throw new Error('Only message input items supported');
    let content = item.content;
    if (Array.isArray(content)) {
      content = content.map(part => {
        if (!part || !['input_text','output_text'].includes(part.type) || typeof part.text !== 'string')
          throw new Error('Only text content parts supported');
        return part.text;
      }).join('\n');
    }
    messages.push({role:item.role, content});
  }
  return promptFrom({...input, messages});
}

function createResponse() {
  return {id:`resp_${crypto.randomUUID()}`, object:'response',
    created_at:Math.floor(Date.now()/1000), model:'deepseek-web',
    status:'in_progress', output:[], error:null, incomplete_details:null, usage:null, store:false};
}
function finishResponse(response, text) {
  // Sub2API requires an object; omit unavailable token counts rather than inventing them.
  return {...response, status:'completed', usage:{}, output:[{
    id:`msg_${crypto.randomUUID()}`, type:'message', role:'assistant', status:'completed',
    content:[{type:'output_text', text, annotations:[], logprobs:[]}],
  }]};
}
function eventStream(res, initial) {
  let sequence = 0;
  const emit = (type, data) => {
    if (!res.destroyed) res.write(`event: ${type}\ndata: ${JSON.stringify({type, sequence_number:sequence++, ...data})}\n\n`);
  };
  emit('response.created', {response:initial});
  emit('response.in_progress', {response:initial});
  return {
    complete(response) {
      const item = response.output[0], part = item.content[0];
      const indices = {item_id:item.id, output_index:0, content_index:0};
      emit('response.output_item.added', {output_index:0, item:{...item, status:'in_progress', content:[]}});
      emit('response.content_part.added', {...indices, part:{...part, text:''}});
      emit('response.output_text.delta', {...indices, delta:part.text, logprobs:[]});
      emit('response.output_text.done', {...indices, text:part.text, logprobs:[]});
      emit('response.content_part.done', {...indices, part});
      emit('response.output_item.done', {output_index:0, item});
      emit('response.completed', {response});
      res.end();
    },
    fail() {
      emit('response.failed', {response:{...initial, status:'failed',
        error:{code:'upstream_error', message:'Browser request failed; check login or upstream state'}}});
      res.end();
    },
  };
}
module.exports = {responsesPrompt, createResponse, finishResponse, eventStream};
