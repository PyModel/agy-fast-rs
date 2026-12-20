(()=>{
"use strict";
const NS=["http","://www.w3.org/2000/svg"].join(""),D=document,$=i=>D.getElementById(i),
S={snap:null,off:false,win:"",wh:false,f:{model:"",hostSurface:"",sessionKind:"",tool:"",telemetrySurface:""},tab:"tools",q:"",sk:"lastTsMs",sd:"desc",es:null,seq:0},
clr=n=>{while(n.firstChild)n.removeChild(n.firstChild)},
el=(t,c,x)=>{const n=D.createElement(t);if(c)n.className=c;if(x!=null)n.textContent=String(x);return n},
sv=(t,a)=>{const n=D.createElementNS(NS,t);if(a)for(const[k,v]of Object.entries(a))n.setAttribute(k,String(v));return n},
fi=n=>{const v=Number(n||0);return Number.isFinite(v)?Math.round(v).toLocaleString("en-US"):"0"},
fc=n=>{const v=Number(n||0),a=Math.abs(v);return !Number.isFinite(v)?"0":a>=1e9?(v/1e9).toFixed(2)+"B":a>=1e6?(v/1e6).toFixed(2)+"M":a>=1e3?(v/1e3).toFixed(1)+"K":String(Math.round(v))},
fp=r=>{const v=Number(r||0);return Number.isFinite(v)?(v*100).toFixed(1)+"%":"0.0%"},
ft=s=>{const v=Number(s||0);return !Number.isFinite(v)||v<=0?"0s":v>=3600?(v/3600).toFixed(1)+"h":v>=60?(v/60).toFixed(1)+"m":v.toFixed(1)+"s"},
fm=u=>(Number(u||0)/1000).toFixed(2)+" ms",
fz=m=>{if(!m)return"—";try{return new Date(Number(m)).toISOString().replace("T"," ").slice(0,19)+"Z"}catch{return String(m)}},
qs=()=>{
const p=new URLSearchParams(),w=S.win;
if(w==="24h")p.set("days","1");else if(w==="7d")p.set("days","7");else if(w==="30d")p.set("days","30");else if(w==="all")p.set("days","all");
for(const[k,v]of Object.entries(S.f))if(v)p.set(k,v);
return p.toString();
},
st=(k,x)=>{const e=$("status-pill");e.className="pill pill-"+k;e.textContent=x},
er=m=>{const b=$("error-banner");b.hidden=!m;b.textContent=m||""},
pg=(p,s)=>{
const b=$("scan-banner");
if(!p||p.done||s==="ready"||S.off){b.hidden=true;return}
b.hidden=false;
const t=Number(p.totalFiles||0),c=Number(p.scannedFiles||0);
$("scan-label").textContent=t>0?"Scanning transcripts (cached: "+fi(p.filesCached)+")…":"Discovering transcripts…";
$("scan-numbers").textContent=fi(c)+" / "+fi(t);
$("scan-bar-fill").setAttribute("width",String(t>0?Math.min(1000,Math.round(c/t*1000)):40));
},
ps=(id,xs,cur,lbl)=>{
const e=$(id),v=cur||"",seen=new Set([""]);clr(e);
const o0=el("option","",lbl);o0.value="";e.appendChild(o0);
for(const x of xs||[])if(!seen.has(x)){seen.add(x);const o=el("option","",x);o.value=x;e.appendChild(o)}
if(v&&!seen.has(v)){const o=el("option","",v);o.value=v;e.appendChild(o)}
e.value=v;
},
stk=t=>{
const g=$("consumption-stack");clr(g);g.appendChild(sv("rect",{x:0,y:0,width:600,height:18,rx:4,class:"bar-track"}));
const tot=Number(t.totalTokens||0);if(tot<=0)return;
let x=0;for(const[c,v]of[["bar-input",t.inputTokens],["bar-cache",t.cacheReadTokens],["bar-output",t.outputTokens]]){
const n=Number(v||0);if(n<=0)continue;const w=n/tot*600;
g.appendChild(sv("rect",{x:x.toFixed(2),y:0,width:Math.max(1,w).toFixed(2),height:18,class:c}));x+=w;
}
},
tl=xs=>{
const box=$("timeline-chart");clr(box);
if(!xs||!xs.length){box.appendChild(el("div","empty-state","No turns or telemetry in this window."));$("timeline-granularity").textContent="UTC";return}
$("timeline-granularity").textContent=xs[0].granularity==="hour"?"Hourly UTC":"Daily UTC";
const W=720,H=200,pl=52,pr=12,pt=14,pb=34,pw=W-pl-pr,ph=H-pt-pb,
mx=Math.max(1,...xs.map(b=>Math.max(Number(b.totalTokens||0),Number(b.telemetryTokensSaved||0)))),
g=sv("svg",{viewBox:`0 0 ${W} ${H}`,role:"img","aria-label":"Consumption and savings timeline"});
for(let i=0;i<=4;i++){
const y=pt+ph*i/4;g.appendChild(sv("line",{x1:pl,y1:y,x2:W-pr,y2:y,stroke:"var(--b1)","stroke-width":1}));
const l=sv("text",{x:pl-6,y:y+3,"text-anchor":"end",class:"chart-axis"});l.textContent=fc(mx*(1-i/4));g.appendChild(l);
}
const step=pw/xs.length,bw=Math.max(2,Math.min(28,step*.44)),cap=$("timeline-tooltip"),ev=Math.max(1,Math.ceil(xs.length/8));
xs.forEach((b,i)=>{
const cx=pl+i*step+step/2,tot=Number(b.totalTokens||0),sav=Number(b.telemetryTokensSaved||0);
if(tot>0){let y=pt+ph;for(const[c,v]of[["bar-input",b.inputTokens],["bar-cache",b.cacheReadTokens],["bar-output",b.outputTokens]]){
const n=Number(v||0);if(n<=0)continue;const h=n/mx*ph;y-=h;
g.appendChild(sv("rect",{x:(cx-bw-.5).toFixed(2),y:y.toFixed(2),width:bw.toFixed(2),height:Math.max(.8,h).toFixed(2),class:c}));
}}
if(sav>0){const sh=sav/mx*ph;g.appendChild(sv("rect",{x:(cx+.5).toFixed(2),y:(pt+ph-sh).toFixed(2),width:bw.toFixed(2),height:Math.max(1,sh).toFixed(2),class:"bar-measured"}))}
if(i%ev===0||i===xs.length-1){const r=String(b.bucket||""),t=sv("text",{x:cx.toFixed(2),y:H-10,"text-anchor":"middle",class:"chart-axis"});t.textContent=(r.length>10?r.slice(5,13):r.slice(5))||r;g.appendChild(t)}
const h=sv("rect",{x:(pl+i*step).toFixed(2),y:pt,width:step.toFixed(2),height:ph,class:"chart-hit"});
h.addEventListener("mouseenter",()=>{cap.textContent=`${b.bucket} | total=${fi(tot)} (in=${fi(b.inputTokens)}, cache=${fi(b.cacheReadTokens)}, out=${fi(b.outputTokens)}, think=${fi(b.estimatedThinkingTokens)}) | telem=${fi(b.telemetryCalls)} calls, saved=${fi(sav)}`});
g.appendChild(h);
});
box.appendChild(g);
},
bd=s=>{
const box=$("breakdown-chart");clr(box);
const ms=(s.transcripts.byModel||[]).slice(0,6),ss=(s.transcripts.bySurface||[]).slice(0,5);
if(!ms.length&&!ss.length){box.appendChild(el("div","empty-state","No model or surface data."));return}
const rows=[];
if(ms.length){rows.push({h:"Models"});for(const m of ms)rows.push({k:"model",l:m.model,v:Number(m.totalTokens||0),c:"bar-input"})}
if(ss.length){rows.push({h:"Host surfaces"});for(const u of ss)rows.push({k:"hostSurface",l:u.surface,v:Number(u.totalTokens||0),c:"bar-cache"})}
const mx=Math.max(1,...rows.filter(r=>!r.h).map(r=>r.v)),W=500,lw=165,vw=64,ba=W-lw-vw-12,g=sv("svg",{viewBox:`0 0 ${W} ${rows.length*22+10}`,role:"img","aria-label":"Consumption by model and surface"});
rows.forEach((r,i)=>{
const y=i*22+6;
if(r.h){const t=sv("text",{x:2,y:y+14,class:"chart-axis"});t.textContent=r.h;g.appendChild(t);return}
const gr=sv("g",{class:"chart-bar-btn"}),lb=sv("text",{x:2,y:y+14,class:"chart-label"}),vt=sv("text",{x:W-2,y:y+14,"text-anchor":"end",class:"chart-axis"});
lb.textContent=r.l.length>24?r.l.slice(0,23)+"…":r.l;vt.textContent=fc(r.v);
gr.append(lb,sv("rect",{x:lw,y:y+4,width:ba,height:12,rx:3,class:"bar-track"}),sv("rect",{x:lw,y:y+4,width:Math.max(2,r.v/mx*ba).toFixed(2),height:12,rx:3,class:r.c}),vt);
gr.addEventListener("click",()=>{S.f[r.k]=S.f[r.k]===r.l?"":r.l;go()});
g.appendChild(gr);
});
box.appendChild(g);
},
tbl=(hd,rs,ft0,os)=>{
const w=el("div","table-scroll"),t=el("table"),th=el("thead"),hr=el("tr"),tb=el("tbody");
hd.forEach(h=>{const e=el("th",h[1]?"num":"",h[0]);if(h[2]&&os){e.dataset.sort=h[2];e.addEventListener("click",()=>os(h[2]))}hr.appendChild(e)});
th.appendChild(hr);t.appendChild(th);
if(!rs.length){const r=el("tr"),c=el("td","empty-state","No matching rows.");c.colSpan=hd.length;r.appendChild(c);tb.appendChild(r)}
else for(const x of rs){const r=el("tr");x.forEach((v,i)=>r.appendChild(el("td",hd[i]&&hd[i][1]?"num":hd[i]&&hd[i][3]?"wrap":"",v)));tb.appendChild(r)}
t.appendChild(tb);
if(ft0){const tf=el("tfoot"),fr=el("tr");ft0.forEach((v,i)=>fr.appendChild(el("td",hd[i]&&hd[i][1]?"num":"",v)));tf.appendChild(fr);t.appendChild(tf)}
w.appendChild(t);return w;
},
rTools=s=>{
const p=$("pane-tools");clr(p);const sum=s.telemetry.summary||{},ts=sum.byTool||[],srcs=s.telemetry.sources||[];
p.append(el("h3","sub-heading","Per-tool telemetry (measured)"),tbl(
[["Tool"],["Calls",1],["Errors",1],["p50",1],["p95",1],["Avg batch",1],["Saved",1],["Comp.",1],["Cache",1],["RT saved",1]],
ts.map(x=>[x.tool,fi(x.calls),fi(x.errors),fm(x.p50Us),fm(x.p95Us),Number(x.avgBatchSize||0).toFixed(2),fi(x.tokensSaved),Number(x.compressionRatio||1).toFixed(2)+"x",x.cacheHitRate==null?"-":fp(x.cacheHitRate),fi(x.roundTripsSaved)]),
["Total",fi(sum.calls),fi(sum.errors),"—","—","—",fi(sum.tokensSaved),Number(sum.overallCompressionRatio||1).toFixed(2)+"x",sum.cacheHitRate==null?"-":fp(sum.cacheHitRate),fi(sum.roundTripsSaved)]
));
p.append(el("h3","sub-heading","Telemetry stores"),tbl(
[["Store"],["Calls",1],["Errors",1],["Bytes",1]],
srcs.map(x=>[x.label,fi(x.calls),fi(x.errors),fi(x.storageBytes)]),
["Total",fi(srcs.reduce((a,x)=>a+Number(x.calls||0),0)),fi(srcs.reduce((a,x)=>a+Number(x.errors||0),0)),fi(srcs.reduce((a,x)=>a+Number(x.storageBytes||0),0))]
));
const sp=s.transcripts.usageSplit;if(!sp)return;
const bs=[["Overall",sp.overall],["Without agy-fast",sp.withoutAgyFast],["With agy-fast",sp.withAgyFast]];
if(sp.bySessionKind)for(const[k,v]of[["Main",sp.bySessionKind.main],["Subagent",sp.bySessionKind.subagent],["Swarm",sp.bySessionKind.swarm]])bs.push([k+" (without)",v.withoutAgyFast],[k+" (with)",v.withAgyFast]);
p.append(el("h3","sub-heading","With vs without agy-fast"),tbl(
[["Cohort"],["Sessions",1],["Turns",1],["Logical ops",1],["Turns/10 ops",1],["Avg ctx",1],["Cache hit",1],["Packing",1]],
bs.map(([n,m])=>[n,fi(m.sessions),fi(m.llmTurns),fi(m.totalLogicalOps),Number(m.turnsPer10LogicalOps||0).toFixed(2),fi(m.avgContextTokens),fp(m.avgCacheHitRate),Number(m.avgAgyFastPacking||0).toFixed(2)+"x"])
));
},
rModels=s=>{
const p=$("pane-models");clr(p);const t=s.transcripts.totals||{};
const row=x=>[x.model||x.surface||x.kind,fi(x.sessions),fi(x.llmTurns),fi(x.inputTokens),fi(x.cacheReadTokens),fi(x.outputTokens),fi(x.totalTokens),fi(x.estimatedThinkingTokens),fp(x.cacheHitRate),fi(x.agyFastCalls)];
const fTot=sess=>["Total",sess,fi(t.llmTurns),fi(t.inputTokens),fi(t.cacheReadTokens),fi(t.outputTokens),fi(t.totalTokens),fi(t.estimatedThinkingTokens),fp(t.cacheHitRate),fi(t.agyFastCalls)];
for(const[title,col,arr,sess]of[["By model","Model",s.transcripts.byModel||[],"—"],["By host surface","Surface",s.transcripts.bySurface||[],fi(t.sessions)],["By session kind","Kind",s.transcripts.bySessionKind||[],fi(t.sessions)]]){
p.append(el("h3","sub-heading",title),tbl([[col],["Sessions",1],["Turns",1],["Input",1],["Cache",1],["Output",1],["Total",1],["Est. think",1],["Cache hit",1],["agy-fast",1]],arr.map(row),fTot(sess)));
}
},
rSess=s=>{
const w=$("sessions-table-wrap");clr(w);
const q=S.q.trim().toLowerCase(),
ls=(s.transcripts.sessions||[]).filter(x=>!q||String(x.sessionId||"").toLowerCase().includes(q)||String(x.surface||"").toLowerCase().includes(q)||String(x.kind||"").toLowerCase().includes(q)||(x.models||[]).some(m=>String(m).toLowerCase().includes(q))),
mul=S.sd==="asc"?1:-1,k=S.sk;
ls.sort((a,b)=>(typeof a[k]==="string"||typeof b[k]==="string")?String(a[k]||"").localeCompare(String(b[k]||""))*mul:(Number(a[k]||0)-Number(b[k]||0))*mul);
const sh=ls.slice(0,250);
$("session-count-label").textContent=ls.length>sh.length?`${fi(sh.length)} of ${fi(ls.length)} sessions`:`${fi(ls.length)} sessions`;
w.appendChild(tbl(
[["Session ID",0,"sessionId"],["Surface",0,"surface"],["Kind",0,"kind"],["Last turn (UTC)",0,"lastTsMs"],["Models"],["Turns",1,"llmTurns"],["Input",1,"inputTokens"],["Cache",1,"cacheReadTokens"],["Output",1,"outputTokens"],["Total",1,"totalTokens"],["Think",1,"estimatedThinkingTokens"],["agy-fast",1,"agyFastCalls"],["Pack",1,"avgPacking"],["Hit",1,"cacheHitRate"]],
sh.map(x=>[x.sessionId,x.surface,x.kind,fz(x.lastTsMs),(x.models||[]).slice(0,2).join(", "),fi(x.llmTurns),fi(x.inputTokens),fi(x.cacheReadTokens),fi(x.outputTokens),fi(x.totalTokens),fi(x.estimatedThinkingTokens),fi(x.agyFastCalls),Number(x.avgPacking||0).toFixed(2)+"x",fp(x.cacheHitRate)]),
null,
c=>{if(S.sk===c)S.sd=S.sd==="asc"?"desc":"asc";else{S.sk=c;S.sd="desc"}if(S.snap)rSess(S.snap)}
));
},
rDiag=s=>{
const p=$("pane-diagnostics");clr(p);const sum=s.telemetry.summary||{},recs=s.recommendations||[];
p.appendChild(el("h3","sub-heading","Tuning recommendations"));
if(!recs.length)p.appendChild(el("div","empty-state","No recommendations in this window."));
else{const l=el("div","rec-list");for(const r of recs){const i=el("div","rec-item"+(r.severity==="warn"?" rec-warn":""));i.append(el("div","rec-title",`[${r.severity}] ${r.id} — ${r.evidence}`),el("code","rec-cmd",r.command),el("p","rec-why",r.rationale));l.appendChild(i)}p.appendChild(l)}
const a=s.transcripts.metrics&&s.transcripts.metrics.cacheMissAttribution;
if(a)p.append(el("h3","sub-heading","Prompt-cache miss attribution"),tbl([["Cause"],["Count",1]],[["Total (non-compact)",fi(a.total)],["Plan switch",fi(a.planModeSwitch)],["Model switch",fi(a.modelSwitch)],["Error retry",fi(a.errorRetry)],["Active slow gap",fi(a.activeSlowGap)],["Idle/wait gap",fi(a.idleOrWaitGap)],["Async wakeup",fi(a.asyncWakeupFast)],["Replica/prefix",fi(a.fastReplicaOrPrefixMiss)],["Compactions",fi(a.compactionResets)],["Dilution turns",fi(a.contextDilutionTurns)]]));
p.append(el("h3","sub-heading","Recent redacted errors"),tbl([["Time (UTC)"],["Code"],["Tool"],["Surface"],["Duration",1],["Summary",0,0,1]],(sum.recentErrors||[]).map(e=>[fz(e.tsMs),e.errorCode,e.tool,e.surface,fm(e.totalUs),e.errorSummary])));
p.append(el("h3","sub-heading","Slowest calls"),tbl([["Time (UTC)"],["Tool"],["Surface"],["Total",1],["Verify",1],["Batch",1],["Emit B",1],["OK"]],(sum.slowest||[]).map(e=>[fz(e.tsMs),e.tool,e.surface,fm(e.totalUs),fm(e.verifyUs),fi(e.batchSize),fi(e.emittedBytes),e.ok?"yes":"no"])));
},
rTab=s=>S.tab==="tools"?rTools(s):S.tab==="models"?rModels(s):S.tab==="sessions"?rSess(s):rDiag(s),
ren=s=>{
S.snap=s;
const t=s.transcripts.totals||{},tm=s.telemetry.summary||{},m=s.savings.measuredDirect||{},md=s.savings.modeledTurnElimination||{},av=s.availableFilters||{};
if(!S.wh&&s.window){
S.wh=true;const w=s.window;
S.win=w.days===1?"24h":w.days===7?"7d":w.days===30?"30d":!w.days&&!w.sinceMs&&!w.untilMs?"all":"";
D.querySelectorAll(".preset-btn").forEach(b=>b.classList.toggle("is-active",b.dataset.window===S.win));
}
$("window-badge").textContent=(s.window&&s.window.label)||"Window";
$("kpi-total-tokens").textContent=fi(t.totalTokens);
$("kpi-input-tokens").textContent=fi(t.inputTokens);
$("kpi-cache-tokens").textContent=fi(t.cacheReadTokens);
$("kpi-output-tokens").textContent=fi(t.outputTokens);
$("kpi-thinking-tokens").textContent=fi(t.estimatedThinkingTokens);
$("kpi-cache-hit").textContent=fp(t.cacheHitRate);
$("kpi-sessions").textContent=fi(t.sessions);
$("kpi-turns").textContent=fi(t.llmTurns);
$("kpi-logical-ops").textContent=fi(t.totalLogicalOps);
$("kpi-turns-per-10").textContent=Number(t.turnsPer10LogicalOps||0).toFixed(2);
$("kpi-time-split").textContent=`${ft(t.activeTimeSec)} / ${ft(t.llmTimeSec)} / ${ft(t.toolExecTimeSec)}`;
$("kpi-measured-saved").textContent=fi(m.tokensSaved);
$("kpi-measured-meta").textContent=`${fi(tm.calls)} calls · ${Number(m.compressionRatio||1).toFixed(2)}x comp · ${fi(m.roundTripsSaved)} RT saved · ${Number(m.concurrencySavedMs||0).toFixed(1)} ms parallel`;
$("kpi-measured-formula").textContent="Measured: "+(m.formula||"");
const cf=String(md.confidence||"unavailable");
$("kpi-modeled-confidence").textContent=cf.charAt(0).toUpperCase()+cf.slice(1)+" confidence";
$("kpi-modeled-range").textContent=`${fc(md.uncachedInputTokensFloor)} – ${fc(md.totalContextTokensCeiling)}`;
$("kpi-modeled-meta").textContent=`${fi(md.avoidedTurnsEstimate)} avoided turns · ${Number(md.withTurnsPer10Ops||0).toFixed(2)} vs ${Number(md.withoutTurnsPer10Ops||0).toFixed(2)} turns/10 ops`;
$("kpi-modeled-formula").textContent="Modeled: "+(md.formula||"");
$("kpi-accounting-note").textContent=s.savings.accountingNote||"";
ps("filter-model",av.models,S.f.model,"All models");
ps("filter-host-surface",av.hostSurfaces,S.f.hostSurface,"All surfaces");
ps("filter-tool",av.tools,S.f.tool,"All tools");
stk(t);tl(s.timeSeries);bd(s);rTab(s);pg(s.scanProgress,s.transcriptStatus);
const tg=s.timings||{},pr=s.scanProgress||{};
$("footer-timings").textContent=`telem ${Number(tg.telemetryMs||0).toFixed(1)}ms · walk ${Number(tg.walkMs||0).toFixed(1)}ms · parse ${Number(tg.parseMs||0).toFixed(1)}ms · agg ${Number(tg.aggregateMs||0).toFixed(1)}ms · cached ${fi(pr.filesCached)} / parsed ${fi(pr.filesParsed)}`;
const cn=s.conservation||{},cb=$("footer-conservation");
cb.className="conservation-badge "+(cn.ok?"conservation-ok":"conservation-bad");
cb.textContent=cn.ok?`Conservation: 0 drift (${fi((cn.checks||[]).length)} checks)`:`Conservation drift: ${fi(cn.driftCount)}`;
st(S.off?"offline":s.transcriptStatus==="scanning"?"scanning":"live",S.off?"Offline export":s.transcriptStatus==="scanning"?"Scanning transcripts":"Live · SSE");
},
filtOff=b=>{
if(!b)return b;
const ml=S.f.model.toLowerCase(),hs=S.f.hostSurface,sk=S.f.sessionKind,tl0=S.f.tool.toLowerCase(),ts=S.f.telemetrySurface,c=JSON.parse(JSON.stringify(b));
if(hs||sk||ml)c.transcripts.sessions=(b.transcripts.sessions||[]).filter(x=>(!hs||x.surface===hs)&&(!sk||x.kind===sk)&&(!ml||(x.models||[]).some(m=>String(m).toLowerCase()===ml)));
if(tl0||ts){const mt=e=>(!tl0||String(e.tool).toLowerCase()===tl0)&&(!ts||e.surface===ts);c.telemetry.summary.byTool=(b.telemetry.summary.byTool||[]).filter(x=>!tl0||String(x.tool).toLowerCase()===tl0);c.telemetry.summary.recentErrors=(b.telemetry.summary.recentErrors||[]).filter(mt);c.telemetry.summary.slowest=(b.telemetry.summary.slowest||[]).filter(mt)}
return c;
},
fet=()=>{
const sq=++S.seq,q=qs();
fetch("/api/snapshot"+(q?"?"+q:""),{cache:"no-store"}).then(r=>{if(!r.ok)throw new Error("HTTP "+r.status);return r.json()}).then(s=>{if(sq===S.seq){er("");ren(s)}}).catch(e=>{if(sq===S.seq){er(String(e.message||e));st("error","Disconnected")}});
},
con=()=>{
if(S.off||typeof EventSource==="undefined")return;
if(S.es){S.es.close();S.es=null}
const q=qs(),es=new EventSource("/api/events"+(q?"?"+q:""));S.es=es;
es.addEventListener("progress",e=>{try{const p=JSON.parse(e.data);pg(p,p.done?"ready":"scanning");if(!p.done)st("scanning","Scanning transcripts")}catch{}});
es.addEventListener("snapshot",e=>{try{er("");ren(JSON.parse(e.data))}catch{}});
es.onerror=()=>{if(S.es===es&&!S.off)st("error","Reconnecting…")};
},
go=()=>{
D.querySelectorAll(".preset-btn").forEach(b=>b.classList.toggle("is-active",b.dataset.window===S.win));
$("filter-model").value=S.f.model;$("filter-host-surface").value=S.f.hostSurface;$("filter-session-kind").value=S.f.sessionKind;$("filter-tool").value=S.f.tool;$("filter-telem-surface").value=S.f.telemetrySurface;
if(S.off){ren(filtOff(window.__AGY_BASE_SNAPSHOT__));return}
fet();con();
},
bind=()=>{
D.querySelectorAll(".preset-btn").forEach(b=>b.addEventListener("click",()=>{S.win=b.dataset.window||"7d";go()}));
for(const[id,k]of[["filter-model","model"],["filter-host-surface","hostSurface"],["filter-session-kind","sessionKind"],["filter-tool","tool"],["filter-telem-surface","telemetrySurface"]])$(id).addEventListener("change",e=>{S.f[k]=e.target.value||"";go()});
$("btn-reset").addEventListener("click",()=>{S.win="7d";S.f={model:"",hostSurface:"",sessionKind:"",tool:"",telemetrySurface:""};S.q="";$("session-search").value="";go()});
$("btn-theme").addEventListener("click",()=>{const r=D.documentElement,c=r.getAttribute("data-theme"),n=c==="dark"?"light":c==="light"?"":"dark";if(n)r.setAttribute("data-theme",n);else r.removeAttribute("data-theme")});
$("btn-export-json").addEventListener("click",()=>{if(!S.snap)return;const u=URL.createObjectURL(new Blob([JSON.stringify(S.snap,null,2)],{type:"application/json"})),a=el("a");a.href=u;a.download="agy-fast-dashboard-snapshot.json";D.body.appendChild(a);a.click();a.remove();URL.revokeObjectURL(u)});
$("session-search").addEventListener("input",e=>{S.q=e.target.value||"";if(S.snap)rSess(S.snap)});
D.querySelectorAll(".tab-btn").forEach(b=>b.addEventListener("click",()=>{const t=b.dataset.tab||"tools";S.tab=t;D.querySelectorAll(".tab-btn").forEach(x=>{const on=x.dataset.tab===t;x.classList.toggle("is-active",on);x.setAttribute("aria-selected",on?"true":"false")});for(const n of["tools","models","sessions","diagnostics"])$("pane-"+n).hidden=n!==t;if(S.snap)rTab(S.snap)}));
},
boot=()=>{
bind();const e=$("agy-fast-snapshot");
if(e&&e.textContent){try{const s=JSON.parse(e.textContent);S.off=true;window.__AGY_BASE_SNAPSHOT__=s;D.querySelectorAll(".preset-btn").forEach(b=>b.disabled=true);ren(s);return}catch(x){er("Bad snapshot: "+String(x.message||x))}}
fet();con();
};
D.readyState==="loading"?D.addEventListener("DOMContentLoaded",boot):boot();
})();
