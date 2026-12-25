import assert from 'node:assert/strict';
import test from 'node:test';
import { readFileSync } from 'node:fs';
import { JSDOM } from 'jsdom';
function page() {
 const html=readFileSync(new URL('../poc/result.html',import.meta.url),'utf8');
 const dom=new JSDOM(html,{runScripts:'outside-only',url:'https://tauri.localhost'}); const calls=[];
 dom.window.__TAURI_INTERNALS__={invoke:(command,args)=>{calls.push({command,args});return Promise.resolve('ok');}};
 dom.window.ResizeObserver=class {observe(){} disconnect(){}};
 for(const s of html.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script>/gi)) dom.window.eval(s[1]);
 return {w:dom.window,d:dom.window.document,calls,close:()=>dom.window.close()};
}
test('failed send offers one retry with request identity and keeps the question',()=>{
 const p=page();try{p.w.__dsfResultSet({turns:[{quote:'完整问题',sendState:'failed',sendMessage:'未确认发送',request:42}]});
 assert.match(p.d.body.textContent,/未确认发送/); const b=p.d.querySelector('[data-send-retry]');assert.ok(b);b.click();b.click();
 assert.equal(p.calls.filter(c=>c.command==='result_retry_send').length,1); assert.equal(p.calls.at(-1).args.request,42);
 assert.match(p.d.body.textContent,/完整问题/);assert.equal(p.d.querySelector('.resume-hint'),null);
 }finally{p.close();}
});
test('reading uses one status through thinking, generation and confirmation, cleared on completion',()=>{
 const p=page();
 try {
  const timers=[];
  const timeout=p.w.setTimeout.bind(p.w);
  p.w.setTimeout=(fn,ms,...args)=>ms===2400 ? timers.push(fn) : timeout(fn,ms,...args);
  const turns=p.d.querySelector('#turns');
  const update=fields=>p.w.__dsfResultStream({sendState:'reading',sendMessage:'读取中…',streaming:true,request:42,...fields});
  update({thinking:'合成思考内容'});
  assert.equal(turns.querySelector('.hint').textContent,'思考中…');
  assert.equal(turns.querySelector('.note'),null);
  update({text:'第一段'});
  update({text:'补齐的正文'});
  timers.shift()();
  assert.equal(turns.querySelector('.hint').textContent,'生成中…','a timer from a previous chunk cannot change the new turn');
  timers.shift()();
  assert.equal(turns.querySelector('.hint').textContent,'正在确认回答…');
  assert.equal(turns.querySelector('.caret'),null);
  update({text:'完整回答',streaming:false,complete:true,sendState:'complete',sendMessage:'已完成'});
  assert.equal(turns.querySelector('.note,.hint,.caret,.resume-hint'),null);
  assert.ok(turns.querySelector('.acts'));
 } finally {p.close();}
});
test('a session warning does not tell users of other sites to log into DeepSeek',()=>{
 const p=page();
 try {
  p.w.__dsfResultSet({turns:[{sessionExpired:true,complete:true,text:'请登录'}]});
  const warning=p.d.querySelector('.warnflag').textContent;
  assert.match(warning,/当前站点/);
  assert.doesNotMatch(warning,/DeepSeek/);
 } finally {p.close();}
});
test('reading and timeout have distinct actions',()=>{
 const p=page();try{p.w.__dsfResultSet({turns:[{quote:'问题',sendState:'reading',streaming:true}]});assert.match(p.d.body.textContent,/读取中/);
 p.w.__dsfResultStream({sendState:'timed-out',sendMessage:'读取超时，可继续读取',note:'回答可能未完成（回读超时降级）',streaming:false,request:42});
 assert.equal(p.d.querySelectorAll('.note').length,1);
 assert.match(p.d.querySelector('.note').textContent,/超时/);
 assert.equal(p.d.querySelectorAll('.resume-hint').length,1);
 assert.equal(p.d.querySelector('[data-send-retry]'),null); const b=p.d.querySelector('.resume-hint');b.click();b.click();
 assert.equal(p.calls.filter(c=>c.command==='result_resume').length,1);
 p.w.__dsfResultStream({sendState:'complete',complete:true,note:'',text:'完整回答',streaming:false,request:42});
 assert.equal(p.d.querySelector('.resume-hint'),null);
 const turns=p.d.querySelector('#turns').textContent;
 assert.match(turns,/完整回答/);
 assert.doesNotMatch(turns,/超时|未完成|继续读取/);
 }finally{p.close();}
});
// Exercise the actual Rust-generated JS templates in a document with reordered evaluations.
function workflowScript(name, ...args) {
 const source=readFileSync(new URL('../src-tauri/src/workflow.rs',import.meta.url),'utf8');
 const section=source.slice(source.indexOf('pub fn '+name+'('));
 const template=section.match(/format!\(\s*"([^"\n]+)"/)[1]; let i=0;
 return template.replace(/\{\}/g,()=>String(args[i++])).replaceAll('{{','{').replaceAll('}}','}');
}
test('panel scripts only run on the selected site outside login routes',()=>{
 const dom=new JSDOM('',{runScripts:'outside-only',url:'https://chatgpt.com/c/123'});
 const w=dom.window;
 try {
  w.executed=0;
  const run=origin=>w.eval(workflowScript('panel_guarded',JSON.stringify([origin]),"(window.executed++,'ran')"));
  for (const other of ['https://chat.deepseek.com','http://chatgpt.com','https://chatgpt.com:8443']) {
   assert.equal(run(other),'no-api');
  }
  dom.reconfigure({url:'https://chatgpt.com/auth/login'});
  assert.equal(run('https://chatgpt.com'),'no-api');
  assert.equal(w.executed,0);
  dom.reconfigure({url:'https://chatgpt.com/c/123?next=sign_in'});
  assert.equal(run('https://chatgpt.com'),'ran');
  assert.equal(w.executed,1);
 } finally { w.close(); }
});
test('late initialization never restores an old request and queued scripts cannot execute',()=>{
 const p=page();try{
 p.w.executed=0;p.w.eval(workflowScript('initialize_script',9));p.w.eval(workflowScript('initialize_script',8));
 assert.equal(p.w.__dsfloatRequest,9);
 assert.equal(p.w.eval(workflowScript('guarded',8,"(window.executed++,'ran')")),'no-api');
 assert.equal(p.w.executed,0);
 assert.equal(p.w.eval(workflowScript('guarded',9,"(window.executed++,'ran')")),'ran');assert.equal(p.w.executed,1);
 p.w.__dsfloatNavigationPending=true;
 assert.equal(p.w.eval(workflowScript('guarded',9,"(window.executed++,'ran')")),'no-api');assert.equal(p.w.executed,1);
 delete p.w.__dsfloatRequest;p.w.__dsfloatNavigationPending=false;
 assert.equal(p.w.eval(workflowScript('guarded',9,"(window.executed++,'ran')")),'no-api');assert.equal(p.w.executed,1);
 }finally{p.close();}
});

test('uncertain delivery has no retry action and keeps the original question',()=>{const p=page();try{p.w.__dsfResultSet({turns:[{quote:'保留完整问题',sendState:'uncertain',sendMessage:'发送结果不确定，请打开面板核对；不会自动重复提交',request:99}]});assert.match(p.d.body.textContent,/发送结果不确定/);assert.match(p.d.body.textContent,/保留完整问题/);assert.equal(p.d.querySelector('[data-send-retry]'),null);assert.equal(p.calls.filter(c=>c.command==='result_retry_send').length,0)}finally{p.close()}});
