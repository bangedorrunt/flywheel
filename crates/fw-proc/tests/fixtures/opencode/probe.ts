// Drives the generated fw plugin inside opencode's own runtime, model-free:
// opencode loads this as a plugin; it imports the fw plugin, hands it a fake
// client and replays one session's events, then writes what was sent.
import {writeFileSync} from 'node:fs';
import {FwHooks} from './opencode-fw.ts';

export const Probe = async (input: any) => {
  const sent: unknown[] = [];
  const client = {session: {promptAsync: async (req: unknown) => { sent.push(req); }}};
  const hooks: any = await FwHooks({...input, client});
  const ev = (type: string, properties: unknown) => hooks.event({event: {type, properties}});
  await hooks['chat.message']({sessionID: 'ses_root', agent: 'build', model: {providerID: 'p', modelID: 'm'}}, {});
  await ev('session.created', {info: {id: 'ses_child', parentID: 'ses_root'}});
  const done = {role: 'assistant', time: {completed: 1}, tokens: {input: 3, output: 2, reasoning: 1, cache: {read: 4, write: 0}}};
  await ev('message.updated', {info: {id: 'msg_1', sessionID: 'ses_root', ...done}});
  await ev('message.updated', {info: {id: 'msg_1', sessionID: 'ses_root', ...done}});
  await ev('message.updated', {info: {id: 'msg_2', sessionID: 'ses_child', ...done}});
  await hooks['tool.execute.after']({tool: 'bash', sessionID: 'ses_root', callID: 'c1', args: {}}, {});
  await hooks['tool.execute.after']({tool: 'read', sessionID: 'ses_child', callID: 'c2', args: {}}, {});
  await ev('session.idle', {sessionID: 'ses_child'});
  await ev('session.idle', {sessionID: 'ses_root'});
  await hooks['chat.message']({sessionID: 'ses_root'}, {});
  await ev('session.status', {sessionID: 'ses_root', status: {type: 'busy'}});
  await ev('session.status', {sessionID: 'ses_root', status: {type: 'retry', attempt: 1, message: 'Free usage exceeded, subscribe to Go', next: 0}});
  await ev('session.error', {sessionID: 'ses_root', error: {name: 'APIError', data: {message: 'x', statusCode: 429, isRetryable: true, responseHeaders: {'retry-after': '60'}}}});
  await ev('session.idle', {sessionID: 'ses_root'});
  await ev('session.idle', {sessionID: 'ses_root'});
  await ev('session.status', {sessionID: 'ses_root', status: {type: 'busy'}});
  await hooks['experimental.session.compacting']({sessionID: 'ses_root'}, {context: []});
  await ev('session.idle', {sessionID: 'ses_root'});
  writeFileSync(process.env.FW_PROBE_OUT!, JSON.stringify(sent));
  return {};
};
