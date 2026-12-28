(()=>{"use strict";const NS=["http","://www.w3.org/2000/svg"].join(""),D=document,$=i=>D.getElementById(i),Q=s=>D.querySelectorAll(s),T=(i,x)=>{$(i).textContent=x},N=x=>+x||0,on=(e,t,f)=>e.addEventListener(t,f),sa=(e,k,v)=>e.setAttribute(k,v),q1=(e,s)=>e.querySelector(s),A=(p,c)=>p.appendChild(c),H=x=>el("h3","sh",x),PAL="0 1 2 3 4 5 6".split(" ").map(i=>"var(--p"+i+")"),WD="Mon Tue Wed Thu Fri Sat Sun".split(" "),IC=["M3 3h8v8H3zm10 0h8v5h-8zm0 7h8v11h-8zM3 13h8v8H3z","M4 19h16M7 16V9m5 7V5m5 11v-4","M4 4h4v4H4zm6 0h4v4h-4zm6 0h4v4h-4zM4 10h4v4H4zm6 0h4v4h-4zm6 0h4v4h-4zM4 16h4v4H4zm6 0h4v4h-4zm6 0h4v4h-4z","M3 12h4l3-7 4 14 3-7h4","M4 7h16M4 12h16M4 17h10","m12 3 9 5-9 5-9-5 9-5Zm-9 9 9 5 9-5M3 16l9 5 9-5","M4 5h16v11H8l-4 3V5z","M12 4 3 20h18L12 4Zm0 6v4m0 3h.01"],FS="fm:model|fs:hostSurface|fk:sessionKind|ft:tool|fts:telemetrySurface".split("|").map(x=>x.split(":")),LS=(k,v)=>{try{return v===undefined?localStorage.getItem(k):localStorage.setItem(k,v)}catch{return null}},fD=(k,o)=>new Date(k+"T00:00:00Z").toLocaleDateString("en-US",{timeZone:"UTC",...o}),fdS=k=>fD(k,{month:"short",day:"numeric",year:"numeric"}),fdL=k=>fD(k,{weekday:"long",month:"long",day:"numeric",year:"numeric"}),S={snap:null,cal:null,calKey:"",cMap:{},off:0,win:"",defaultWin:"",mode:"tokens",f:{},tab:"tools",q:"",sk:"lastTsMs",sd:"desc",day:"",es:null,streamRetry:0,verified:0,healthGen:0,streamLost:0,feedErr:0,stopped:0},clr=n=>{while(n.firstChild)n.removeChild(n.firstChild)},el=(t,c,x)=>{const n=D.createElement(t);if(c)n.className=c;if(x!=null)n.textContent=x+"";return n},sv=(t,a)=>{const n=D.createElementNS(NS,t);for(const[k,v]of Object.entries(a))sa(n,k,v+"");return n},rc=(g,a)=>A(g,sv("rect",a)),tx=(g,x,y,t,c,a)=>{const l=sv("text",{x,y,class:c||"ca"});if(a)sa(l,"text-anchor",a);l.textContent=t;A(g,l)},bg=(x,c)=>el("span","bg"+(c?" "+c:""),x),mv=(e,c,r)=>{sa(e,"x",27+c*17);sa(e,"y",17+r*17)},fi=n=>Number.isFinite(N(n))?Math.round(N(n)).toLocaleString("en-US"):"0",fc=n=>{const v=N(n),a=Math.abs(v);return a>=1e9?(v/1e9).toFixed(1)+"B":a>=1e6?(v/1e6).toFixed(1)+"M":a>=1e3?(v/1e3).toFixed(1)+"K":""+Math.round(v)},fp=r=>(N(r)*100).toFixed(1)+"%",ch=r=>r==null?"-":fp(r),fm=u=>(N(u)/1e3).toFixed(2)+" ms",f2=x=>N(x).toFixed(2),f1=x=>N(x).toFixed(1),fx=x=>f2(x||1)+"x",fz=m=>m?new Date(N(m)).toISOString().replace("T"," ").slice(0,19)+"Z":"—",sm=(a,k)=>fi(a.reduce((z,x)=>z+N(x[k]),0)),tok=x=>[x.llmTurns,x.inputTokens,x.cacheReadTokens,x.outputTokens,x.totalTokens,x.estimatedThinkingTokens].map(fi),qs=w0=>{const p=new URLSearchParams(),w=w0===undefined?S.win:w0;if(w)p.set("days",{"24h":1,"7d":7,"30d":30}[w]||w);for(const[k,v]of Object.entries(S.f))if(v)p.set(k,v);return p+""},isDk=()=>{const a=D.documentElement.getAttribute("data-theme");return a?a==="dark":!!(window.matchMedia&&matchMedia("(prefers-color-scheme:dark)").matches)},synT=()=>{const b=$("btn-theme"),d=isDk();sa(b,"aria-pressed",d+"");b.title=d?"Light":"Dark"},st=(k,x)=>{const e=$("st");e.className="pl "+({live:"g",scanning:"b",offline:"a",error:"r"}[k]||"");clr(e);e.append(el("span","dt"),D.createTextNode(x))},er=m=>{const b=$("eb");b.hidden=!m;b.textContent=m||""},pg=(p,s)=>{const b=$("sb");if(!p||p.done||s==="ready"||S.off||!S.snap||!liveConnected()||S.feedErr){b.hidden=1;return}b.hidden=0;const t=N(p.totalFiles),c=N(p.scannedFiles);T("sl",t>0?`Scanning (${fi(p.filesCached)}c)…`:"Discovering…");T("snb",`${fi(c)}/${fi(t)}`);sa($("sbf"),"width",t>0?Math.min(1e3,Math.round(c/t*1e3)):40)},ps=(id,xs,cur,lbl)=>{const e=$(id),v=cur||"",sn=new Set([""]);clr(e);A(e,new Option(lbl,""));for(const x of xs||[])if(!sn.has(x)){sn.add(x);A(e,new Option(x,x))}if(v&&!sn.has(v))A(e,new Option(v,v));e.value=v;updDd(e)},clsDd=ex=>{Q(".dd.open").forEach(w=>{if(w!==ex){w.classList.remove("open");const t=q1(w,".ddt"),m=q1(w,".ddm");if(t)sa(t,"aria-expanded","false");if(m)m.hidden=1}})},updDd=sel=>{const w=sel._dd;if(!w)return;const b=q1(w,".ddt"),l=q1(w,".ddl"),m=q1(w,".ddm");b.disabled=sel.disabled;b.title=sel.title||"";const os=[...sel.options],cu=os.find(o=>o.value===sel.value)||os[0];l.textContent=cu?cu.text:"";clr(m);os.forEach(o=>{const s=cu?o===cu:0,bt=el("button","ddo"),k=el("span","ddk");bt.type="button";sa(bt,"role","option");sa(bt,"aria-selected",s+"");if(s){const g=sv("svg",{viewBox:"0 0 16 16","aria-hidden":"true"});A(g,sv("path",{d:"M3.5 8.5 6.5 11.5 12.5 4.5"}));A(k,g)}bt.append(k,el("span","",o.text));on(bt,"click",()=>{const cg=sel.value!==o.value;sel.value=o.value;clsDd();b.focus();if(cg)sel.dispatchEvent(new Event("change"));else updDd(sel)});A(m,bt)})},syncDd=()=>{Q("select.sel").forEach(updDd)},mkDd=sel=>{if(sel._dd)return;const w=el("span","dd");sel.parentNode.insertBefore(w,sel);A(w,sel);sel.classList.add("sel-n");sel.tabIndex=-1;sa(sel,"aria-hidden","true");const b=el("button","ddt"),l=el("span","ddl"),c=sv("svg",{viewBox:"0 0 16 16",class:"ddc","aria-hidden":"true"});A(c,sv("path",{d:"M4 6l4 4 4-4"}));b.type="button";sa(b,"aria-haspopup","listbox");sa(b,"aria-expanded","false");const al=sel.getAttribute("aria-label"),ab=sel.getAttribute("aria-labelledby");if(al)sa(b,"aria-label",al);if(ab)sa(b,"aria-labelledby",ab);b.append(l,c);const m=el("div","ddm");sa(m,"role","listbox");m.hidden=1;w.append(b,m);sel._dd=w;on(b,"click",e=>{e.stopPropagation();if(b.disabled)return;const op=!w.classList.contains("open");clsDd(w);if(op){w.classList.toggle("ddr",b.getBoundingClientRect().left+Math.max(b.offsetWidth,180)>window.innerWidth-16);w.classList.add("open");sa(b,"aria-expanded","true");m.hidden=0;const s0=q1(m,'.ddo[aria-selected="true"]')||q1(m,".ddo");if(s0)s0.focus()}else{w.classList.remove("open");sa(b,"aria-expanded","false");m.hidden=1}});on(w,"keydown",e=>{if(!w.classList.contains("open"))return;if(e.key==="Escape"){e.preventDefault();clsDd();b.focus();return}if(e.key==="ArrowDown"||e.key==="ArrowUp"){e.preventDefault();const os=[...m.querySelectorAll(".ddo")];if(!os.length)return;const ix=os.indexOf(D.activeElement),nx=e.key==="ArrowDown"?(ix+1)%os.length:(ix<=0?os.length-1:ix-1);os[nx].focus()}});updDd(sel)},rBreak=t=>{const g=$("cs"),lg=$("tblg");clr(g);clr(lg);const tot=N(t.totalTokens),sg=[["Input",t.inputTokens,"var(--ti)"],["Output",t.outputTokens,"var(--to)"],["Cache read",t.cacheReadTokens,"var(--tc)"]];if(tot>0){let x=0;const cp=sv("clipPath",{id:"cp0"});rc(cp,{width:960,height:16,rx:8});A(g,cp);const gg=sv("g",{"clip-path":"url(#cp0)"});for(const[,v,c]of sg){const n=N(v);if(n>0){const w=n/tot*960;rc(gg,{x:f2(x),width:f2(Math.max(2,w)),height:16,fill:c,stroke:"var(--s)","stroke-width":1.5});x+=w}}A(g,gg)}else rc(g,{width:960,height:16,rx:8,class:"tk"});for(const[lb,v,c]of[...sg,["Thinking (in out)",t.estimatedThinkingTokens,"var(--tt)"]]){const i=el("span","lgi"),d=el("i","ld");d.style.background=c;i.append(d,D.createTextNode(lb+" "),el("strong","mn",fc(v)),D.createTextNode(" "+fp(tot>0?N(v)/tot:0)));A(lg,i)}},srcP=(b,m)=>{const s=m?b.byToolSaved:b.bySurface,e=s?Object.entries(s):[];if(e.length)return e;const v=m?N(b.telemetryTokensSaved):N(b.totalTokens);return v>0?[[m?"Direct":"Total",v]]:[]},rUsage=s=>{const box=$("tc"),lg=$("ul"),cap=$("tt");clr(box);clr(lg);const xs=s.timeSeries||[],m=S.mode==="saved";if(!xs.length){A(box,el("div","em","No data."));cap.textContent="";return{}}const tt={};for(const b of xs)for(const[k,v]of srcP(b,m))tt[k]=(tt[k]||0)+N(v);const sr=Object.entries(tt).sort((a,b)=>b[1]-a[1]||a[0].localeCompare(b[0])),ks=sr.slice(0,6).map(x=>x[0]),ser=sr.length>6?[...ks,"Other"]:ks,cm={};let gi=0;ser.forEach((k,i)=>cm[k]=m?PAL[i%PAL.length]:k==="CLI"?PAL[0]:PAL[1+(gi++%(PAL.length-1))]);const mx=Math.max(1,...xs.map(b=>m?N(b.telemetryTokensSaved):N(b.totalTokens))),g=sv("svg",{viewBox:"0 0 980 248",role:"img","aria-label":"Usage"});for(const r of[0,.5,1]){const y=14+206*(1-r);A(g,sv("line",{x1:54,y1:f2(y),x2:968,y2:f2(y),stroke:"var(--b)"}));tx(g,46,f2(y+4),fc(mx*r),"ca","end")}const st=914/xs.length,bw=Math.max(4,Math.min(34,st*.72));xs.forEach((b,i)=>{const bm={};for(const[k,v]of srcP(b,m)){const tk=ks.includes(k)?k:"Other";bm[tk]=(bm[tk]||0)+N(v)}const cx=54+i*st+st/2,pt=ser.map(k=>[k,bm[k]||0]).filter(p=>p[1]>0);let y=220;pt.forEach(([k,v],j)=>{const h=Math.max(2,v/mx*206),gp=j?1:0;y-=h;rc(g,{x:f2(cx-bw/2),y:f2(y),width:f2(bw),height:f2(Math.max(1.5,h-gp)),rx:j===pt.length-1?2.5:0,fill:cm[k],stroke:"none"})});if(!i||i===xs.length-1||(xs.length>4&&i===xs.length>>1)){const r=b.bucket+"";tx(g,f2(cx),242,r.length===10?fdS(r):r.slice(5,13)+"Z","ca",!i?"start":i===xs.length-1?"end":"middle")}const h=sv("rect",{x:f2(54+i*st),y:14,width:f2(st),height:206,class:"ch"});on(h,"mouseenter",()=>cap.textContent=`${b.bucket} · ${m?fi(b.telemetryTokensSaved)+" saved":fi(b.totalTokens)+" tok"}`+(pt.length?" · "+pt.map(([k,v])=>`${k}: ${fc(v)}`).join(", "):""));A(g,h)});A(box,g);ser.forEach(k=>{const b=el("button","lgi"),d=el("i","ld"),fk=m?"tool":"hostSurface";d.style.background=cm[k];b.type="button";k!=="Other"&&!S.off?(b.classList.toggle("off",!!S.f[fk]&&S.f[fk]!==k),on(b,"click",()=>{S.f[fk]=S.f[fk]===k?"":k;go()})):b.disabled=1;b.append(d,D.createTextNode(k));A(lg,b)});return cm},rCal=(cal,cm)=>{const mp={};for(const b of(cal&&cal.timeSeries)||[]){const k=(b.bucket+"").slice(0,10);if(!/^\d{4}-\d\d-\d\d$/.test(k))continue;const d=mp[k]||(mp[k]={t:0,s:0,n:0,f:{}});d.t+=N(b.totalTokens);d.s+=N(b.telemetryTokensSaved);d.n+=N(b.llmTurns);for(const[sk,v]of Object.entries(b.bySurface||{}))d.f[sk]=(d.f[sk]||0)+N(v)}const ks=Object.keys(mp).sort(),eMs=ks.length?Date.parse(ks[ks.length-1]+"T00:00:00Z"):Date.now(),eD=(new Date(eMs).getUTCDay()+6)%7,sMs=eMs-(364+eD)*864e5,ds=[],wd=[0,0,0,0,0,0,0];let act=0,bst=0,rn=0,tD=0,bg0={k:"",t:0,n:0};for(let i=0;i<=364+eD;i++){const dt=new Date(sMs+i*864e5),k=dt.toISOString().slice(0,10),d=mp[k],v=d?d.t:0;ds.push({k,dt,v});if(v>0){act++;if(++rn>bst)bst=rn;wd[(dt.getUTCDay()+6)%7]+=v;tD+=v;if(v>bg0.t)bg0={k,t:v,n:d.n}}else rn=0}let cur=0;for(let i=ds.length-1;i>=0;i--){if(ds[i].v>0)cur++;else if(i<ds.length-1)break}const nz=ds.filter(x=>x.v>0).map(x=>x.v).sort((a,b)=>a-b),q=p=>nz.length?nz[Math.min(nz.length-1,Math.floor(nz.length*p))]:1,q1=q(.25),q2=q(.5),q3=q(.8),lv=v=>v<=0?0:v<=q1?1:v<=q2?2:v<=q3?3:4,l3=ds.slice(-30),lt=l3.reduce((a,x)=>a+x.v,0),pt=ds.slice(-60,-30).reduce((a,x)=>a+x.v,0),la=l3.filter(x=>x.v>0).length;for(const[k,v]of Object.entries({cad:`${fi(act)} active days`,kst:`${fi(cur)} days`,ksts:`Longest ${fi(bst)} days`,kp:fc(lt),kps:pt>0?`${lt>=pt?"↑":"↓"} ${Math.abs(Math.round((lt-pt)/pt*100))}% vs prior 30d`:`${la}/30 active`,ka:fc(la>0?lt/la:0),kas:`${la}/30 active`}))T(k,v);if(!S.day||!ds.some(x=>x.k===S.day))S.day=ks.length?ks[ks.length-1]:ds[ds.length-1].k;const hm=$("hm");clr(hm);const g=sv("svg",{viewBox:"0 0 933 141",role:"img","aria-label":"Heatmap"});let pm=-1;for(let c=0;c<53&&c*7<ds.length;c++){const dt=ds[c*7].dt,m=dt.getUTCMonth();if(m!==pm){pm=m;tx(g,28+c*17,12,dt.toLocaleDateString("en-US",{month:"short",timeZone:"UTC"}))}}for(const[r,lb]of[[0,"Mo"],[2,"We"],[4,"Fr"],[6,"Su"]])tx(g,0,29+r*17,lb);const sh=k=>{const d=mp[k];T("hml",`${fdS(k)} · ${d?fc(d.t):"0"}`);T("hmd",fdL(k));T("hmv",d?fc(d.t):"0");T("hms",d?`tok · ${fc(d.s)} saved · ${fi(d.n)} turns`:"none");const hp=$("hmp");clr(hp);if(d)Object.entries(d.f).sort((a,b)=>b[1]-a[1]).slice(0,4).forEach(([sf,v],i)=>{const it=el("span","hpc"),sq=el("i");sq.style.background=cm[sf]||(sf==="CLI"?PAL[0]:PAL[1+(i%(PAL.length-1))]);it.append(sq,D.createTextNode(sf+" "),el("strong","mn",fc(v)));A(hp,it)})},sl=sv("rect",{width:16,height:16,rx:3.5,class:"hsel"});ds.forEach((x,i)=>{const c=Math.floor(i/7),r=i%7,e=sv("rect",{x:28+c*17,y:18+r*17,width:14,height:14,rx:3,fill:`var(--h${lv(x.v)})`,class:"hc"});if(x.k===S.day)mv(sl,c,r);on(e,"mouseenter",()=>T("hml",`${fdS(x.k)} · ${fc(x.v)}`));on(e,"click",()=>{S.day=x.k;mv(sl,c,r);sh(x.k)});A(g,e)});A(g,sl);A(hm,g);sh(S.day);const mxW=Math.max(1,...wd),pI=wd.indexOf(mxW);T("hpd",tD>0?fD("2024-01-0"+(pI+1),{weekday:"long"}):"—");T("hpds",tD>0?`${fc(mxW)} · ${Math.round(mxW/tD*100)}% of total`:"No data");T("hbd",bg0.t>0?fc(bg0.t)+" tokens":"—");T("hbds",bg0.t>0?`${fdS(bg0.k)} · ${fi(bg0.n)} turns`:"No data");const hbc=$("hbc");clr(hbc);const hg=sv("svg",{viewBox:"0 0 920 185",role:"img","aria-label":"Weekdays"}),gw=920/7;wd.forEach((v,i)=>{const h=Math.max(4,v/mxW*125),cx=gw*i+gw/2,pk=i===pI&&v>0;tx(hg,f2(cx),f2(142-h),fc(v),pk?"cb":"ca","middle");rc(hg,{x:f2(cx-28),y:f2(150-h),width:56,height:f2(h),rx:5,fill:pk?"var(--hp)":"var(--hb)",stroke:"none"});tx(hg,f2(cx),172,WD[i],pk?"cb":"ca","middle")});A(hbc,hg)},tbl=(sp,rs,f0,os)=>{const hd=sp.split("|").map(x=>{const[l,sk]=x.split(":");return[l.replace(/[#~]$/,""),l.endsWith("#"),sk,l.endsWith("~")]}),w=el("div","ts"),t=el("table"),th=el("thead"),hr=el("tr"),tb=el("tbody"),rw=(a,f)=>{const r=el("tr");a.forEach((v,i)=>{const c=el("td",hd[i][1]?"num":!f&&hd[i][3]?"wrap":"");v instanceof Node?A(c,v):c.textContent=v==null?"":v+"";A(r,c)});return r};hd.forEach(h=>{const e=el("th",h[1]?"num":"");if(h[2]&&os){const b=el("button","sbtn",h[0]+(S.sk===h[2]?S.sd==="asc"?" ↑":" ↓":""));b.type="button";on(b,"click",()=>os(h[2]));A(e,b)}else e.textContent=h[0];A(hr,e)});A(th,hr);A(t,th);if(!rs.length){const r=el("tr"),c=el("td","em","No rows.");c.colSpan=hd.length;A(r,c);A(tb,r)}else rs.forEach(x=>A(tb,rw(x)));A(t,tb);if(f0){const tf=el("tfoot");A(tf,rw(f0,1));A(t,tf)}A(w,t);return w},rTools=s=>{const p=$("p0");clr(p);const u=s.telemetry.summary||{},ts=u.byTool||[],sr=s.telemetry.sources||[];p.append(H("Per-tool telemetry"),tbl("Tool|Calls#|Errors#|p50#|p95#|Batch#|Saved#|Comp.#|Cache#|RT#",ts.map(x=>[x.tool,fi(x.calls),fi(x.errors),fm(x.p50Us),fm(x.p95Us),f2(x.avgBatchSize),fi(x.tokensSaved),fx(x.compressionRatio),ch(x.cacheHitRate),fi(x.roundTripsSaved)]),["Total",fi(u.calls),fi(u.errors),"—","—","—",fi(u.tokensSaved),fx(u.overallCompressionRatio),ch(u.cacheHitRate),fi(u.roundTripsSaved)]),H("Telemetry stores"),tbl("Store|Calls#|Errors#|Bytes#",sr.map(x=>[x.label,fi(x.calls),fi(x.errors),fi(x.storageBytes)]),["Total",sm(sr,"calls"),sm(sr,"errors"),sm(sr,"storageBytes")]));const sp=s.transcripts.usageSplit;if(!sp)return;const bs=[["Overall",sp.overall],["Without",sp.withoutAgyFast],["With agy-fast",sp.withAgyFast]],bk=sp.bySessionKind;if(bk)for(const k of["main","subagent","swarm"])bs.push([k+" (w/o)",bk[k].withoutAgyFast],[k+" (w/)",bk[k].withAgyFast]);p.append(H("With vs without agy-fast"),tbl("Cohort|Sess#|Turns#|Ops#|/10#|Ctx#|Cache#|Pack#",bs.map(([n,m])=>[n,fi(m.sessions),fi(m.llmTurns),fi(m.totalLogicalOps),f2(m.turnsPer10LogicalOps),fi(m.avgContextTokens),fp(m.avgCacheHitRate),f2(m.avgAgyFastPacking)+"x"])))},rModels=s=>{const p=$("p1");clr(p);const t=s.transcripts.totals||{},bm=s.transcripts.byModel||[],be=s.transcripts.byEffort||[],bsSum=xs=>xs.reduce((z,x)=>z+N(x.agyFastByTool&&x.agyFastByTool.batch_search),0);p.append(H("By model"),tbl("Model|Family|Effort|Sess#|Turns#|Input#|Cache#|Output#|Total#|Think#|Hit#|agy-fast#|batch_search#",bm.map(x=>[x.model,x.family||"—",bg(x.effort||"unknown",x.effort==="xhigh"||x.effort==="max"?"a":x.effort==="high"?"b":""),fi(x.sessions),...tok(x),fp(x.cacheHitRate),fi(x.agyFastCalls),fi(x.agyFastByTool&&x.agyFastByTool.batch_search)]),["Total","—","—","—",...tok(t),fp(t.cacheHitRate),fi(t.agyFastCalls),fi(bsSum(bm))]));if(be.length)p.append(H("By effort"),tbl("Effort|Sess#|Turns#|Input#|Cache#|Output#|Total#|Think#|Hit#|agy-fast#|batch_search#",be.map(x=>[bg(x.effort,x.effort==="xhigh"||x.effort==="max"?"a":x.effort==="high"?"b":""),fi(x.sessions),...tok(x),fp(x.cacheHitRate),fi(x.agyFastCalls),fi(x.agyFastByTool&&x.agyFastByTool.batch_search)]),["Total","—",...tok(t),fp(t.cacheHitRate),fi(t.agyFastCalls),fi(bsSum(be))]));for(const[l,c,k,ss]of[["surface","Surface","bySurface",fi(t.sessions)],["kind","Kind","bySessionKind",fi(t.sessions)]])p.append(H("By "+l),tbl(c+"|Sess#|Turns#|Input#|Cache#|Output#|Total#|Think#|Hit#|agy-fast#",(s.transcripts[k]||[]).map(x=>[x.surface||x.kind,fi(x.sessions),...tok(x),fp(x.cacheHitRate),fi(x.agyFastCalls)]),["Total",ss,...tok(t),fp(t.cacheHitRate),fi(t.agyFastCalls)]));const o=s.transcripts.orchestrator;if(o&&(N(o.sessions)>0||(o.topTransitions&&o.topTransitions.length))){p.append(H("Orchestrator handoffs"),tbl("Metric|Value#",[["Orchestrator sessions",fi(o.sessions)],["Cross-family sessions",fi(o.crossFamilySessions)],["Mid-turn switches",fi(o.midTurnSwitches)],["Cross-family switches",fi(o.crossFamilySwitches)],["Handoff cache misses",fi(o.handoffCacheMisses)],["Manual switch misses",fi(o.manualSwitchCacheMisses)],["agy-fast turns in orch",fi(o.agyFastTurns)],["agy-fast calls in orch",fi(o.agyFastCalls)],["Tokens in orch sessions",fc(o.totalTokens)]]));if(o.topTransitions&&o.topTransitions.length)p.append(H("Model transitions"),tbl("From|To|Mid-turn#|Manual#|Cross-family",o.topTransitions.map(x=>[x.fromModel,x.toModel,fi(x.midTurnCount),fi(x.manualCount),bg(x.crossFamily?"yes":"no",x.crossFamily?"a":"")])))}const si=s.transcripts.subagentInheritance;if(si&&N(si.totalSpawns)>0){p.append(H("Subagent & swarm inheritance"),tbl("Metric|Count#",[["Total spawns",fi(si.totalSpawns)],["Linked spawns",fi(si.linkedSpawns)],["Unlinked spawns",fi(si.unlinkedSpawns)],["Inherit mode",fi(si.inheritSpawns)],["Tier alias (pro/flash)",fi(si.tierAliasSpawns)],["Explicit override",fi(si.explicitOverrideSpawns)],["Orchestrator parent spawns",fi(si.orchestratorParentSpawns)],["Executor-step inherited",fi(si.executorStepInheritedSpawns)],["Effort downgraded",fi(si.effortDowngradedSpawns)],["Child became Orchestrator",fi(si.childOrchestratorSpawns)]]));if(si.patterns&&si.patterns.length)p.append(H("Inheritance patterns"),tbl("Tool|Mode|Parent active|Child start|Child primary|Count#|Primary match|Downgraded at start",si.patterns.slice(0,40).map(x=>[x.tool,bg(x.requestedMode,x.requestedMode==="inherit"?"b":x.requestedMode==="tier_alias"?"a":"g"),x.parentActiveModel,x.childStartModel||"(unknown)",x.childPrimaryModel,fi(x.count),x.exactMatch==null?bg("unknown"):bg(x.exactMatch?"exact":"changed",x.exactMatch?"g":"a"),x.effortDowngraded==null?(x.requestedMode==="inherit"?bg("unknown"):"\u2014"):bg(x.effortDowngraded?"yes":"no",x.effortDowngraded?"r":"")])))}const at=s.telemetry&&s.telemetry.summary&&s.telemetry.summary.attribution;if(at&&(N(at.attributedCalls)>0||N(at.unattributedCalls)>0||N(at.hookAttributedCalls)>0)){p.append(H("Live telemetry attribution"),tbl("Channel|Calls#",[["Directly attributed (hooks / SEP-414 / W3C env)",fi(at.attributedCalls)],["Unattributed (raw MCP/CLI without host context)",fi(at.unattributedCalls)],["W3C trace-linked",fi(at.tracedCalls)],["Session-correlated (hashed key)",fi(at.sessionCorrelatedCalls)],["Hook PostToolUse observed calls",fi(at.hookAttributedCalls)]]));if(at.byHookTool&&at.byHookTool.length)p.append(H("Live PostToolUse tool attribution"),tbl("Tool|Model|Family|Effort|Calls#",at.byHookTool.map(x=>[x.tool,x.model,x.family,bg(x.effort,x.effort==="xhigh"||x.effort==="max"?"a":""),fi(x.calls)])));if(at.byModel&&at.byModel.length)p.append(H("Live telemetry by model"),tbl("Model|Family|Effort|Calls#|Errors#",at.byModel.map(x=>[x.model,x.family,bg(x.effort,x.effort==="xhigh"||x.effort==="max"?"a":""),fi(x.calls),fi(x.errors)])))}},rSess=s=>{const w=$("stw");clr(w);const q=S.q.trim().toLowerCase(),ls=(s.transcripts.sessions||[]).filter(x=>!q||[x.sessionId,x.surface,x.kind,x.isOrchestrator?"orchestrator":"",...(x.models||[]),...(x.efforts||[])].join(" ").toLowerCase().includes(q)),ml=S.sd==="asc"?1:-1,k=S.sk;ls.sort((a,b)=>(typeof a[k]==="string"||typeof b[k]==="string")?(a[k]||"").localeCompare(b[k]||"")*ml:(N(a[k])-N(b[k]))*ml);const sh=ls.slice(0,250);T("scl",ls.length>sh.length?`${fi(sh.length)}/${fi(ls.length)}`:`${fi(ls.length)} sess`);const kindCell=x=>{const b=bg(x.kind,{swarm:"b",subagent:"g"}[x.kind]||"");if(!x.isOrchestrator)return b;const sp=el("span","");sp.append(b,D.createTextNode(" "),bg("orch","a"));return sp};A(w,tbl("Session:sessionId|Surface:surface|Kind:kind|UTC:lastTsMs|Models|Turns#:llmTurns|Input#:inputTokens|Cache#:cacheReadTokens|Out#:outputTokens|Total#:totalTokens|Think#:estimatedThinkingTokens|agy#:agyFastCalls|Pack#:avgPacking|Hit#:cacheHitRate",sh.map(x=>[x.sessionId,x.surface,kindCell(x),fz(x.lastTsMs),(x.models||[]).slice(0,2).join(", "),...tok(x),fi(x.agyFastCalls),f2(x.avgPacking)+"x",fp(x.cacheHitRate)]),null,c=>{S.sk===c?S.sd=S.sd==="asc"?"desc":"asc":(S.sk=c,S.sd="desc");if(S.snap)rSess(S.snap)}))},
    narrowQuery = matchMedia("(max-width:920px)"),
    syncSidebarLabel = () => {
      const toggle = $("sidebar-toggle"), shell = q1(D, ".sh0");
      if (!toggle || !shell) return;
      const expanded = !shell.classList.contains("compact");
      const alert = narrowQuery.matches && !expanded && toggle.hasAttribute("data-alert");
      const label = narrowQuery.matches ? "Toggle navigation menu" : "Toggle sidebar";
      const tip = narrowQuery.matches
        ? (expanded ? "Close navigation menu" : "Open navigation menu")
        : (expanded ? "Collapse sidebar" : "Expand sidebar");
      sa(toggle, "aria-label", alert ? label + " (diagnostics alert)" : label);
      toggle.title = alert ? tip + " (diagnostics alert)" : tip;
    },
    bindSidebar = () => {
      const shell = q1(D, ".sh0"), toggle = $("sidebar-toggle");
      const show = expanded => {
        shell.classList.toggle("compact", !expanded);
        sa(toggle, "aria-expanded", String(expanded));
        syncSidebarLabel();
      };
      let desktopOpen = LS("agy_fast_sidebar") !== "compact";
      const sync = () => {
        if (narrowQuery.matches && $("sidebar-nav").contains(D.activeElement)) toggle.focus({preventScroll:true});
        show(!narrowQuery.matches && desktopOpen);
      };
      sync();
      requestAnimationFrame(() => requestAnimationFrame(() => shell.classList.add("sb-ready")));
      on(narrowQuery, "change", sync);
      on(toggle, "click", () => {
        const open = shell.classList.contains("compact");
        show(open);
        if (!narrowQuery.matches) {
          desktopOpen = open;
          LS("agy_fast_sidebar", open ? "expanded" : "compact");
        }
      });
      on(q1(D, ".sb"), "keydown", e => {
        if (narrowQuery.matches && e.key === "Escape" && !shell.classList.contains("compact")) {
          show(false);
          toggle.focus();
        }
      });
      Q(".nb").forEach(button => {
        button.title = button.textContent.trim();
        sa(button, "aria-label", button.title);
        on(button, "click", e => {
          if (narrowQuery.matches) {
            const hadFocus = $("sidebar-nav").contains(D.activeElement);
            show(false);
            if (hadFocus || e.detail === 0) toggle.focus({preventScroll:true});
          }
        });
      });
    },
    errorKey = "agy_fast_errors_through",
    errorView = {through: 0},
    diagOpen = {recs: false, cache: false},
    diagFold = (key, title, meta, content) => {
      const open = !!diagOpen[key];
      const wrap = el("div", "diag-fold" + (open ? " open" : ""));
      const btn = el("button", "diag-ft");
      btn.type = "button";
      btn.id = "diag-toggle-" + key;
      const panelId = "diag-panel-" + key;
      sa(btn, "aria-expanded", String(open));
      sa(btn, "aria-controls", panelId);
      const chev = sv("svg", {viewBox: "0 0 16 16", class: "diag-chev", "aria-hidden": "true"});
      A(chev, sv("path", {d: "M4 6l4 4 4-4"}));
      btn.append(el("span", "diag-fl", title), el("span", "diag-fm mn", meta), chev);
      const fw = el("div", "diag-fw"), fi0 = el("div", "diag-fi"), fb = el("div", "diag-fb");
      fw.id = panelId;
      fw.inert = !open;
      A(fb, content);
      A(fi0, fb);
      A(fw, fi0);
      on(btn, "click", () => {
        const next = !diagOpen[key];
        diagOpen[key] = next;
        wrap.classList.toggle("open", next);
        sa(btn, "aria-expanded", String(next));
        fw.inert = !next;
      });
      wrap.append(btn, fw);
      return wrap;
    },
    ISSUE_ORIGIN = "https://github.com/PyModel/agy-fast-rs/issues",
    ISSUE_NEW_URL = ISSUE_ORIGIN + "/new",
    ISSUE_URL_LIMIT = 6000,
    ISSUE_BUNDLE_SOFT_LIMIT = 4800,
    BUG_ICON_D = "M9.5 4.8 8 3M14.5 4.8 16 3M9 7.5a3 3 0 0 1 6 0M7.5 11.5a4.5 4 0 0 1 9 0v3.5a4.5 4.5 0 0 1-9 0v-3.5ZM12 7.5v12M7.5 10 4.5 8.5M16.5 10l3-1.5M7.5 13H4M16.5 13H20M7.5 16 4.5 18M16.5 16l3 2",
    TRASH_ICON_D = "M4 6h16M9 6V4a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2M18 6l-.8 13a2 2 0 0 1-2 1.8H8.8a2 2 0 0 1-2-1.8L6 6M10 10.5v6M14 10.5v6",
    EXT_ICON_D = "M14 5h5v5M10 14 19 5M19 14v5H5V5h5",
    iconSvg = d => {
      const g = sv("svg", {viewBox: "0 0 24 24", "aria-hidden": "true"});
      A(g, sv("path", {d}));
      return g;
    },
    cleanInline = x => String(x == null ? "" : x).replace(/[\u0000-\u001f\u007f]+/g, " ").replace(/\s+/g, " ").trim(),
    truncChars = (x, max) => {
      const chars = Array.from(x);
      return chars.length <= max ? x : chars.slice(0, Math.max(1, max - 1)).join("").trimEnd() + "…";
    },
    mdCell = x => cleanInline(x).replace(/\|/g, "\\|").replace(/`/g, "'"),
    mdFence = x => {
      let n = 3;
      for (const m of String(x || "").matchAll(/`+/g)) n = Math.max(n, m[0].length + 1);
      return "`".repeat(n);
    },
    privacyFindings = text => {
      const s = String(text || ""), hits = [];
      const noUrls = s.replace(/\b(?!file:\/\/)[a-zA-Z][a-zA-Z0-9+.-]*:\/\/(?:<path>|\[[^\s"'`,;)\[\]{}<>]*\]|\{[^\s"'`,;)\[\]{}<>]*\}|[^\s"'`,;)\[\]{}<>])+/gi, " ");
      if (/(?:^|[\s"'`(=:\[,;)\]{}<>])file:\/\/(?!<path>(?:$|[\s"'`,;)>}]|\](?=$|[\s"'`,;)(>}])))((?:<path>|\[[^\s"'`,;)\[\]{}<>]*\]|\{[^\s"'`,;)\[\]{}<>]*\}|[^\s"'`,;)\[\]{}<>])+)/i.test(s)
        || /(?:^|[\s"'`(=:\[,;)\]{}<>])\/+(?:Users|home|Volumes|private|root|mnt|var|tmp|etc|opt|srv|data)\/[^\s"'`)>}]+/.test(noUrls)
        || /(?:\\\\+[?.]\\+|\b)[A-Za-z]:(?:\\[^\s"'`)>}]+|\/[^/\s"'`)>}][^\s"'`)>}]*)/.test(noUrls)
        || /\\\\+[^\s\\"'`)>}]+\\+[^\s"'`)>}]+/.test(noUrls)) hits.push("absolute path");
      if (/\b(?:gh[pousr]_[A-Za-z0-9]{12,}|github_pat_[A-Za-z0-9_]{12,}|sk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_-]{16,}|A(?:KIA|SIA)[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})/.test(s)
        || /\b(?:password|passwd|secret|api[_-]?key|token|access[_-]?token)["']?\s*[:=]\s*["']?(?!(?:\[REDACTED(?:_PRIVATE_KEY)?\]|<redacted>)(?:$|[\s"'`,;)\]}]))[^\s"']|\bauthorization\s*:\s*(?:bearer|basic)\s+(?!(?:\[REDACTED(?:_PRIVATE_KEY)?\]|<redacted>)(?:$|[\s"'`,;)\]}]))\S/i.test(s)
        || /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----/.test(s)) hits.push("credential");
      if (/[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/.test(s)) hits.push("email");
      return hits;
    },
    diagAnomalies = s => {
      const u = s?.telemetry?.summary || {};
      const driftCount = s?.conservation && !s.conservation.ok ? Math.max(1, N(s.conservation.driftCount)) : 0;
      const telemetryReadErrors = N(s?.telemetry?.telemetryReadErrors);
      const unsupportedLines = N(u.unsupportedLines);
      const corruptLines = N(u.corruptLines);
      const droppedEvents = N(u.droppedEvents);
      const skippedFilesCount = N(s?.transcripts?.skippedFilesCount);
      return {
        driftCount,
        telemetryReadErrors,
        unsupportedLines,
        corruptLines,
        droppedEvents,
        skippedFilesCount,
        hasAny: !!(driftCount || telemetryReadErrors || unsupportedLines || corruptLines || droppedEvents || skippedFilesCount)
      };
    },
    errorFlags = e => {
      const out = [];
      if (N(e.batchSize) > 1) out.push("batch=" + fi(e.batchSize));
      if (e.wireClamped) out.push("wire_clamped");
      if (e.rollbackTriggered) out.push("rollback_triggered");
      if (N(e.driftRecovered) > 0) out.push("drift_recovered=" + fi(e.driftRecovered));
      if (N(e.checksFailed) > 0) out.push("checks_failed=" + fi(e.checksFailed));
      return out;
    },
    buildIssueUrl = (title, body) => {
      const u = new URL(ISSUE_NEW_URL);
      u.searchParams.set("labels", "bug");
      u.searchParams.set("title", truncChars(cleanInline(title) || "bug(diagnostics): issue report", 200));
      u.searchParams.set("body", body || "");
      return u.href;
    },
    buildSearchUrl = q => {
      const u = new URL(ISSUE_ORIGIN);
      u.searchParams.set("q", cleanInline(q) || "is:issue");
      return u.href;
    },
    envLines = (s, opts) => {
      const rt = s?.runtime || {};
      const lines = [
        "## Environment",
        `- **agy-fast-mcp**: ${rt.version ? "v" + cleanInline(rt.version) : "unknown"}`,
        `- **Platform**: ${rt.os || rt.arch ? cleanInline((rt.os || "?") + "/" + (rt.arch || "?")) : "unknown"}`,
        `- **Dashboard mode**: ${S.off ? "offline HTML export" : "live local server"}`,
        `- **Window**: ${cleanInline(s?.window?.label || "all")}`
      ];
      if (errorView.through) lines.push(`- **Error view cutoff**: hidden through ${fz(errorView.through)}`);
      if (opts.filters) {
        const active = Object.entries(s.filters || {}).filter(([, v]) => v).map(([k, v]) => `${k}=${cleanInline(v)}`);
        lines.push(`- **Active filters**: ${active.length ? active.join(", ") : "none"}`);
      }
      return lines;
    },
    healthLines = s => {
      const a = diagAnomalies(s), cn = s?.conservation || {};
      const checks = Array.isArray(cn.checks) ? cn.checks.length : 0;
      return [
        "## Diagnostics Health",
        `- **Conservation**: ${cn.ok !== false ? `ok (0 drift across ${fi(checks)} checks)` : `DRIFT (${fi(a.driftCount)})`}`,
        `- **Telemetry store**: ${fi(a.telemetryReadErrors)} read errors, ${fi(a.unsupportedLines)} unsupported records, ${fi(a.corruptLines)} corrupt lines, ${fi(a.droppedEvents)} dropped events`,
        `- **Transcripts**: ${fi(a.skippedFilesCount)} skipped files`
      ];
    },
    composeIssueDraft = (ctx, opts) => {
      const s = ctx.snap, u = s?.telemetry?.summary || {}, rt = s?.runtime || {};
      const visible = visibleErrors(u);
      const anomalies = opts.health ? diagAnomalies(s) : {};
      if (ctx.mode === "single" && ctx.error) {
        const e = ctx.error;
        const tool = cleanInline(e.tool || "unknown");
        const code = cleanInline(e.errorCode || "tool_error");
        const surface = cleanInline(e.surface || "unknown");
        const summary = cleanInline(e.errorSummary || "");
        const headline = summary ? ` — ${summary}` : "";
        const title = truncChars(`bug(${tool}): ${code} on ${surface}${headline}`, 100);
        const same = visible.filter(x => x.tool === e.tool && x.errorCode === e.errorCode && x.surface === e.surface);
        const codeTotal = N(u.errorCounts?.[e.errorCode]);
        const flags = errorFlags(e);
        const fence = mdFence(summary);
        const parts = [
          "## Summary",
          `\`${tool}\` failed with \`${code}\` on \`${surface}\` at \`${fz(e.tsMs)}\`.`,
          ""
        ];
        if (summary) parts.push(`${fence}text`, summary, fence, "");
        parts.push(
          "## Error Details",
          "| Field | Value |",
          "| --- | --- |",
          `| Timestamp (UTC) | \`${fz(e.tsMs)}\` |`,
          `| Tool | \`${mdCell(tool)}\` |`,
          `| Error code | \`${mdCell(code)}\` |`,
          `| Surface | \`${mdCell(surface)}\` |`,
          `| Duration | \`${fm(e.totalUs)}\` |`,
          `| Workspace hash | \`${mdCell(e.ws || "—")}\` |`
        );
        if (flags.length) parts.push(`| Flags | \`${mdCell(flags.join(", "))}\` |`);
        if (opts.counts) {
          const oldest = same.reduce((m, x) => Math.min(m, N(x.tsMs)), N(e.tsMs));
          const newest = same.reduce((m, x) => Math.max(m, N(x.tsMs)), N(e.tsMs));
          const countText = codeTotal > same.length
            ? `${fi(same.length)} matching in recent list (${fi(codeTotal)} total \`${mdCell(code)}\` in window)`
            : `${fi(Math.max(1, same.length))} in visible window`;
          parts.push(`| Occurrences | ${countText} |`);
          if (same.length > 1) parts.push(`| Matching span | \`${fz(oldest)}\` to \`${fz(newest)}\` |`);
        }
        parts.push("");
        if (opts.health) parts.push(...healthLines(s), "");
        parts.push(...envLines(s, opts));
        parts.push(`- **Fingerprint**: \`tool=${tool} code=${code} surface=${surface} version=${rt.version || "unknown"} os=${rt.os || "?"}/${rt.arch || "?"}\``);
        parts.push("", "## Steps to Reproduce", "1. ", "", "## Expected Behavior", "");
        return {
          title,
          body: parts.join("\n"),
          searchUrl: buildSearchUrl(`is:issue ${tool} ${code}`),
          badges: [{text: code, cls: "r"}]
        };
      }
      // Consolidated diagnostics bundle report
      const groupMap = new Map();
      for (const e of visible) {
        const key = `${e.tool}\0${e.errorCode}\0${e.surface}`;
        const cur = groupMap.get(key);
        if (!cur) {
          groupMap.set(key, {
            tool: cleanInline(e.tool || "unknown"),
            code: cleanInline(e.errorCode || "tool_error"),
            surface: cleanInline(e.surface || "unknown"),
            count: 1,
            latestTs: N(e.tsMs),
            summary: cleanInline(e.errorSummary || ""),
            flags: new Set(errorFlags(e))
          });
        } else {
          cur.count += 1;
          if (N(e.tsMs) >= cur.latestTs) {
            cur.latestTs = N(e.tsMs);
            if (e.errorSummary) cur.summary = cleanInline(e.errorSummary);
          }
          for (const f of errorFlags(e)) cur.flags.add(f);
        }
      }
      const groups = [...groupMap.values()].sort((a, b) => b.count - a.count || b.latestTs - a.latestTs);
      const anomalyLabels = [];
      if (anomalies.driftCount) anomalyLabels.push(`conservation drift (${fi(anomalies.driftCount)})`);
      if (anomalies.telemetryReadErrors) anomalyLabels.push(`${fi(anomalies.telemetryReadErrors)} telemetry read errors`);
      if (anomalies.unsupportedLines) anomalyLabels.push(`${fi(anomalies.unsupportedLines)} unsupported records`);
      if (anomalies.corruptLines) anomalyLabels.push(`${fi(anomalies.corruptLines)} corrupt lines`);
      if (anomalies.droppedEvents) anomalyLabels.push(`${fi(anomalies.droppedEvents)} dropped events`);
      if (anomalies.skippedFilesCount) anomalyLabels.push(`${fi(anomalies.skippedFilesCount)} skipped files`);

      let title;
      if (groups.length === 1) {
        const g = groups[0];
        title = truncChars(`bug(${g.tool}): ${g.code} on ${g.surface} (${fi(g.count)}x in ${cleanInline(s?.window?.label || "window")})`, 100);
      } else if (groups.length > 1) {
        const top = groups[0];
        title = truncChars(`bug(diagnostics): ${fi(visible.length)} errors across ${fi(groups.length)} groups (${top.tool}/${top.code})`, 100);
      } else if (anomalyLabels.length) {
        title = truncChars(`bug(diagnostics): ${anomalyLabels.join(", ")}`, 100);
      } else {
        title = "bug(diagnostics): dashboard issue report";
      }

      const intro = ["## Summary"];
      if (groups.length) {
        intro.push(`Reporting ${fi(visible.length)} visible error(s) across ${fi(groups.length)} unique group(s) from Diagnostics.`);
      } else if (anomalyLabels.length) {
        intro.push(`Reporting diagnostics anomalies: ${anomalyLabels.join(", ")}.`);
      } else {
        intro.push("Describe the bug encountered in AGY FAST.");
      }

      const tail = [];
      if (opts.health) tail.push("", ...healthLines(s));
      tail.push("", ...envLines(s, opts), "", "## Steps to Reproduce", "1. ", "", "## Expected Behavior", "");

      let body;
      if (groups.length) {
        const header = ["", "## Grouped Errors", "| Count | Code | Tool | Surface | Latest (UTC) | Sample |", "| ---: | --- | --- | --- | --- | --- |"];
        const included = [];
        let omitted = 0;
        for (let i = 0; i < groups.length; i++) {
          const g = groups[i];
          const flagNote = g.flags.size ? ` [${[...g.flags].join(", ")}]` : "";
          const sample = mdCell(truncChars(g.summary + flagNote, 110));
          const row = `| ${fi(g.count)} | \`${mdCell(g.code)}\` | \`${mdCell(g.tool)}\` | \`${mdCell(g.surface)}\` | \`${fz(g.latestTs)}\` | ${sample ? `\`${sample}\`` : "—"} |`;
          const left = groups.length - i - 1;
          const note = left > 0 ? ["", `_… and ${fi(left)} more error group(s) omitted to fit URL budget._`] : [];
          const candidate = [...intro, ...header, ...included, row, ...note, ...tail].join("\n");
          if (included.length > 0 && buildIssueUrl(title, candidate).length > ISSUE_BUNDLE_SOFT_LIMIT) {
            omitted = groups.length - i;
            break;
          }
          included.push(row);
        }
        const omitLine = omitted > 0 ? ["", `_… and ${fi(omitted)} more error group(s) omitted to fit URL budget._`] : [];
        body = [...intro, ...header, ...included, ...omitLine, ...tail].join("\n");
      } else {
        body = [...intro, ...tail].join("\n");
      }

      const searchQuery = groups.length
        ? `is:issue ${groups[0].tool} ${groups[0].code}`
        : (anomalies.driftCount ? "is:issue conservation drift" : "is:issue diagnostics");
      const badges = [];
      if (groups.length) badges.push({text: `${fi(visible.length)} errors`, cls: "r"});
      else if (anomalies.driftCount) badges.push({text: "drift", cls: "r"});
      else if (anomalies.hasAny) badges.push({text: "health alert", cls: "a"});
      return {title, body, searchUrl: buildSearchUrl(searchQuery), badges};
    },
    issueState = {ctx: null, dirty: false, triggerId: "", statusTimer: 0, copyId: 0},
    clearState = {through: 0, snap: null, confirmed: false},
    issueModalOpen = () => {
      const d = $("issue-dialog");
      return !!(d && d.open);
    },
    clearModalOpen = () => {
      const d = $("clear-dialog");
      return !!(d && d.open);
    },
    anyModalOpen = () => issueModalOpen() || clearModalOpen(),
    setIssueStatus = (msg, ttl) => {
      const el0 = $("issue-status");
      if (!el0) return;
      if (issueState.statusTimer) { clearTimeout(issueState.statusTimer); issueState.statusTimer = 0; }
      el0.textContent = msg || "";
      if (msg && ttl) issueState.statusTimer = setTimeout(() => { issueState.statusTimer = 0; el0.textContent = ""; }, ttl);
    },
    resetIssueCopy = () => {
      issueState.copyId++;
      setIssueStatus("");
    },
    readIssueOpts = () => ({
      counts: !!$("issue-opt-counts")?.checked,
      health: !!$("issue-opt-health")?.checked,
      filters: !!$("issue-opt-filters")?.checked
    }),
    syncIssueControls = () => {
      const titleInput = $("issue-title"), bodyInput = $("issue-body");
      const openLink = $("issue-open"), budgetEl = $("issue-budget"), warnEl = $("issue-privacy-warn");
      if (!titleInput || !bodyInput || !openLink) return;
      const title = titleInput.value, body = bodyInput.value;
      const exactUrl = buildIssueUrl(title, body);
      const len = exactUrl.length, over = len > ISSUE_URL_LIMIT;
      if (over) {
        openLink.href = buildIssueUrl(
          title,
          "<!-- Report exceeded GitHub URL length limit. Click Copy Markdown in the AGY FAST dashboard and paste here. -->\n"
        );
        openLink.dataset.overflow = "1";
        clr(openLink);
        openLink.append(D.createTextNode("Open blank issue"), iconSvg(EXT_ICON_D));
        budgetEl.textContent = `Over URL limit (${fi(len)}/${fi(ISSUE_URL_LIMIT)}). Copy Markdown, then paste.`;
        budgetEl.className = "mn idlg-over";
      } else {
        openLink.href = exactUrl;
        openLink.dataset.overflow = "0";
        clr(openLink);
        openLink.append(D.createTextNode("Open on GitHub"), iconSvg(EXT_ICON_D));
        budgetEl.textContent = `URL ${fi(len)} / ${fi(ISSUE_URL_LIMIT)} chars`;
        budgetEl.className = "mn mu";
      }
      const findings = privacyFindings(title + "\n" + body);
      warnEl.hidden = !findings.length;
      warnEl.textContent = findings.length
        ? `Possible ${findings.join(", ")} detected in draft. Review or redact before posting.`
        : "";
      const resetBtn = $("issue-reset");
      if (resetBtn) resetBtn.hidden = !issueState.dirty;
      for (const id of ["issue-opt-counts", "issue-opt-health", "issue-opt-filters"]) {
        const box = $(id);
        if (box) {
          box.disabled = issueState.dirty;
          box.parentElement.title = issueState.dirty ? "Reset draft to toggle generated sections" : "";
        }
      }
    },
    applyIssueDraft = () => {
      if (!issueState.ctx) return;
      const draft = composeIssueDraft(issueState.ctx, readIssueOpts());
      issueState.dirty = false;
      const titleEl = $("issue-title"), bodyEl = $("issue-body");
      titleEl.value = draft.title;
      bodyEl.value = draft.body;
      bodyEl.scrollTop = 0;
      const scrollBody = q1($("issue-dialog"), ".idlg-body");
      if (scrollBody) scrollBody.scrollTop = 0;
      $("issue-search").href = draft.searchUrl;
      const badges = $("issue-badges");
      clr(badges);
      for (const b of draft.badges) A(badges, bg(b.text, b.cls));
      resetIssueCopy();
      syncIssueControls();
    },
    copyIssueMarkdown = () => {
      const bodyEl = $("issue-body"), dlg = $("issue-dialog");
      const text = bodyEl ? bodyEl.value : "";
      const id = ++issueState.copyId;
      const done = ok => {
        if (id !== issueState.copyId) return;
        if (ok) {
          setIssueStatus("Copied Markdown to clipboard.", 3000);
          return;
        }
        if (bodyEl) { bodyEl.focus(); bodyEl.select(); }
        setIssueStatus("Copy blocked. Press Cmd/Ctrl+C.", 5000);
      };
      const fallback = () => {
        if (id !== issueState.copyId) return;
        const ta = el("textarea", "sr-copy");
        try {
          ta.value = text;
          sa(ta, "readonly", "");
          A(dlg || D.body, ta);
          ta.focus({preventScroll: true});
          ta.select();
          const ok = D.execCommand && D.execCommand("copy");
          if (ok) $("issue-copy")?.focus({preventScroll: true});
          done(!!ok);
        } catch {
          done(false);
        } finally {
          ta.remove();
        }
      };
      if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
        navigator.clipboard.writeText(text).then(() => done(true), fallback);
      } else {
        fallback();
      }
    },
    openIssueModal = (ctx, triggerId) => {
      const dlg = $("issue-dialog");
      if (!dlg) return;
      issueState.ctx = ctx;
      issueState.triggerId = triggerId || "";
      const hasFilters = Object.values(ctx.snap.filters || {}).some(Boolean);
      const countsBox = $("issue-opt-counts");
      if (countsBox) {
        countsBox.checked = true;
        countsBox.parentElement.hidden = ctx.mode !== "single";
      }
      const healthBox = $("issue-opt-health");
      if (healthBox) healthBox.checked = ctx.mode === "bundle" || diagAnomalies(ctx.snap).hasAny;
      const filtersBox = $("issue-opt-filters");
      if (filtersBox) filtersBox.checked = hasFilters;
      applyIssueDraft();
      showDialog(dlg);
      const bodyEl = $("issue-body"), scrollBody = q1(dlg, ".idlg-body");
      if (bodyEl) bodyEl.scrollTop = 0;
      if (scrollBody) scrollBody.scrollTop = 0;
      $("issue-title")?.focus({preventScroll: true});
    },
    showDialog = dlg => {
      if (dlg.open) return;
      if (typeof dlg.showModal === "function") dlg.showModal();
      else sa(dlg, "open", "");
    },
    bindDismiss = (dlg, restore) => {
      const close = () => {
        if (!dlg.open) return;
        if (typeof dlg.close === "function") dlg.close();
        else {
          dlg.removeAttribute("open");
          restore();
        }
      };
      let backdropDown = false;
      on(dlg, "pointerdown", e => { backdropDown = e.target === dlg; });
      on(dlg, "click", e => {
        const down = backdropDown;
        backdropDown = false;
        if (down && e.target === dlg) close();
      });
      on(dlg, "keydown", e => { if (e.key === "Escape" && typeof dlg.showModal !== "function") close(); });
      on(dlg, "close", restore);
      return close;
    },
    focusDiagnostic = target => {
      target?.focus({preventScroll: true});
      if (target?.closest(".err-tbl")) target.scrollIntoView({block: "nearest", inline: "nearest"});
    },
    restoreIssueFocus = () => {
      resetIssueCopy();
      issueState.ctx = null;
      const id = issueState.triggerId;
      issueState.triggerId = "";
      focusDiagnostic((id && $(id)) || $("report-errors") || $("clear-errors") || $("t3"));
    },
    bindIssueDialog = () => {
      const dlg = $("issue-dialog");
      if (!dlg) return;
      const ic = $("issue-icon");
      if (ic && !ic.firstChild) A(ic, iconSvg(BUG_ICON_D));
      const closeIssueModal = bindDismiss(dlg, restoreIssueFocus);
      on($("issue-close"), "click", closeIssueModal);
      for (const id of ["issue-title", "issue-body"]) {
        on($(id), "input", () => {
          resetIssueCopy();
          issueState.dirty = true;
          syncIssueControls();
        });
      }
      for (const id of ["issue-opt-counts", "issue-opt-health", "issue-opt-filters"]) {
        on($(id), "change", () => { if (!issueState.dirty) applyIssueDraft(); });
      }
      on($("issue-reset"), "click", applyIssueDraft);
      on($("issue-copy"), "click", copyIssueMarkdown);
    },
    openClearModal = (count, through, snap) => {
      const dlg = $("clear-dialog");
      if (!dlg) return;
      clearState.through = through;
      clearState.snap = snap;
      clearState.confirmed = false;
      const desc = $("clear-dialog-desc");
      if (desc) {
        const noun = count === 1 ? "visible error" : "visible errors";
        desc.textContent = `Hide ${fi(count)} ${noun} through ${fz(through)} across all filters.`;
      }
      showDialog(dlg);
      $("clear-cancel")?.focus({preventScroll: true});
    },
    restoreClearFocus = () => {
      const targetId = clearState.confirmed ? "restore-errors" : "clear-errors";
      clearState.confirmed = false;
      ($(targetId) || $("report-errors") || $("t3"))?.focus({preventScroll: true});
    },
    bindClearDialog = () => {
      const dlg = $("clear-dialog");
      if (!dlg) return;
      const ic = $("clear-icon");
      if (ic && !ic.firstChild) A(ic, iconSvg(TRASH_ICON_D));
      const confirmBtn = $("clear-confirm");
      if (confirmBtn && !confirmBtn.firstChild) {
        confirmBtn.append(iconSvg(TRASH_ICON_D), el("span", "", "Clear old errors"));
      }
      const closeClearModal = bindDismiss(dlg, restoreClearFocus);
      on($("clear-close"), "click", closeClearModal);
      on($("clear-cancel"), "click", closeClearModal);
      on(confirmBtn, "click", () => {
        const through = clearState.through;
        const snap = S.snap || clearState.snap;
        clearState.confirmed = true;
        closeClearModal();
        if (through > 0 && snap) {
          errorView.through = through;
          if (!S.off) LS(errorKey, String(through));
          rDiag(snap, "restore-errors");
          updateDot(snap);
        }
      });
    },
    visibleErrors = u => (u.recentErrors || []).filter(e => !errorView.through || e.tsMs > errorView.through),
    updateDot = s => {
      const u = s.telemetry.summary || {};
      const pending = u.recentErrors?.length ? visibleErrors(u).length : N(u.errors);
      const alert = !!(pending || diagAnomalies(s).hasAny || s.telemetry.connections?.truncated || N(s.telemetry.connections?.readErrors));
      $("nd").hidden = !alert;
      $("sidebar-toggle").toggleAttribute("data-alert", alert);
      syncSidebarLabel();
    },
    renderErrors = (p, s) => {
      const errors = visibleErrors(s.telemetry.summary || {});
      const latest = errors.reduce((max, e) => Math.max(max, N(e.tsMs)), 0);
      const heading = el("div", "row error-heading"), actions = el("div", "rt");
      const change = (through, keepFocus) => {
        errorView.through = through;
        if (!S.off) LS(errorKey, String(through));
        rDiag(s, keepFocus ? (through ? "restore-errors" : "clear-errors") : "");
        updateDot(s);
      };
      const line = sv("svg", {class: "error-line", viewBox: "0 0 100 12", preserveAspectRatio: "none", "aria-hidden": "true"});
      A(line, sv("line", {class: "el-base", x1: "0", y1: "6", x2: "100", y2: "6", "vector-effect": "non-scaling-stroke"}));
      A(line, sv("line", {class: "el-flow", x1: "0", y1: "6", x2: "100", y2: "6", "vector-effect": "non-scaling-stroke"}));
      heading.append(H("Errors"), line, actions);
      if (errorView.through) {
        const restore = el("button", "bq", "Show all errors");
        restore.type = "button";
        restore.id = "restore-errors";
        on(restore, "click", e => change(0, p.contains(D.activeElement) || e.detail === 0));
        actions.append(el("span", "ry", "Hidden through " + fz(errorView.through)), restore);
      }
      if (latest > 0) {
        const clear = el("button", "bt bt-ic");
        clear.type = "button";
        clear.id = "clear-errors";
        clear.title = "Hide errors through the latest row across all filters. Keep telemetry and totals.";
        clear.append(iconSvg(TRASH_ICON_D), el("span", "", "Clear old errors"));
        on(clear, "click", () => openClearModal(errors.length, latest, s));
        actions.append(clear);
      }
      const reportAll = el("button", "bt bt-ic");
      reportAll.type = "button";
      reportAll.id = "report-errors";
      reportAll.title = "Draft a scrubbed GitHub issue from Diagnostics";
      reportAll.append(iconSvg(BUG_ICON_D), el("span", "", "Report issue"));
      on(reportAll, "click", () => openIssueModal({mode: "bundle", snap: s}, "report-errors"));
      actions.append(reportAll);
      let bodyNode;
      if (errors.length) {
        const seenTs = new Map();
        bodyNode = tbl("UTC|Code|Tool|Surface|Dur#|Summary~|Report", errors.map(e => {
          const ts = N(e.tsMs), dup = seenTs.get(ts) || 0;
          seenTs.set(ts, dup + 1);
          const btnId = `err-bug-${ts}-${dup}`;
          const btn = el("button", "ib err-bug");
          btn.type = "button";
          btn.id = btnId;
          btn.title = "Report this error on GitHub";
          sa(btn, "aria-label", `Report bug for ${cleanInline(e.tool || "tool")} ${cleanInline(e.errorCode || "error")} at ${fz(e.tsMs)}`);
          A(btn, iconSvg(BUG_ICON_D));
          on(btn, "click", () => openIssueModal({mode: "single", error: e, snap: s}, btnId));
          const summaryCell = e.errorSummary ? e.errorSummary : el("span", "mu", "—");
          return [fz(e.tsMs), bg(e.errorCode, "r"), e.tool, e.surface, fm(e.totalUs), summaryCell, btn];
        }));
        bodyNode.classList.add("err-tbl");
      } else {
        const summary = s.telemetry.summary || {};
        let message = "No errors.";
        if (!s.telemetry.enabled) message = "Telemetry is disabled.";
        else if (summary.coverage !== "complete") message = "Incomplete telemetry. The error count is unknown.";
        else if (!N(summary.calls)) message = "No calls recorded in this window.";
        else if (errorView.through) message = "No new errors. Telemetry and totals are unchanged.";
        bodyNode = el("div", "em", message);
      }
      p.append(heading, bodyNode);
    },
    renderCoverage=(p,s)=>{
      const {summary:u,connections:c,enabled}=s.telemetry;
      const h=u.attribution?.sessionHealth, m=s.transcripts.metrics;
      const count=(n,label,plural=label+"s")=>fi(n)+" "+(N(n)===1?label:plural);
      if(!enabled || u.coverage!=="complete"){
        const warning=el("div","ri rw diag-fold");
        sa(warning,"role","status");
        const counts=[count(u.unsupportedLines,"unsupported record"),count(u.corruptLines,"malformed record"),
          count(u.readErrors,"read error"),count(u.droppedEvents,"dropped event")];
        warning.append(el("strong","",enabled?"Incomplete telemetry":"Telemetry recording is disabled"),
          el("p","ry",counts.join(" · ")),el("p","ry","Totals include readable records only. Telemetry tuning is unavailable."));
        A(p,warning);
      }
      if(!h || !c)return;
      const panel=el("div","rl");
      const active=N(c.loaded)+N(c.ready)+N(c.used)+N(c.idle);
      const rows=[
        ["MCP",`${fi(c.loaded)} loaded · ${fi(c.ready)} ready · ${fi(c.used)} used · ${fi(c.idle)} idle · ${fi(c.stale)} stale at capture`],
        ["Direct calls",`${fi(h.callsWithSession)} of ${fi(h.toolCalls)} with session keys · ${fi(h.callsWithRoot)} with root keys`],
        ["Sessions",`${count(h.sessions,"session")} · ${count(h.children,"child","children")} · ${fi(h.rootsWithStart)} of ${count(h.roots,"root")} with recorded starts`],
        ["Hooks",`${fi(h.hookSuccess)} successful · ${fi(h.hookFailed)} failed · ${fi(h.hookUnknown)} unknown`],
        ["Matches",`${fi(h.matchedRequests)} exact · ${count(h.unmatchedCalls,"unmatched call")} · ${count(h.unmatchedObservations,"unmatched observation")}`],
        ["Outcomes",`${count(h.failedChecks,"failed check")} in ${count(h.checkFailureCalls,"call")} · ${count(h.otherToolErrors,"other tool error")}`]
      ];
      if(m && N(m.sessions))rows.push(["Snapshots",`${fi(m.sessionsWithSnapshot)} of ${count(m.sessions,"transcript session")}`]);
      if(c.truncated || N(c.readErrors))A(panel,el("div","ri rw","The connection scan is incomplete."));
      A(panel,tbl("Signal|Evidence~",rows));
      A(p,diagFold("coverage","Session coverage",`${count(active,"connection")} · ${fi(h.callsWithSession)}/${fi(h.toolCalls)} calls linked`,panel));
    },
    rDiag=(s, nextFocus)=>{
      const modalOpen = anyModalOpen();
      const p=$("p3"), hadFocus = !modalOpen && p.contains(D.activeElement), target = nextFocus || (hadFocus ? D.activeElement.id : "");
      clr(p);
      const u=s.telemetry.summary||{},rc=s.recommendations||[];
      renderCoverage(p,s);
      let recContent;
      if(!rc.length)recContent=el("div","em","None.");
      else{
        recContent=el("div","rl");
        for(const r of rc){
          const wn=r.severity==="warn",i=el("div","ri"+(wn?" rw":"")),hd=el("div","rt");
          hd.append(bg(r.severity,wn?"a":"b"),el("span","",r.id+" — "+r.evidence));
          i.append(hd,el("code","rc",r.command),el("p","ry",r.rationale));
          A(recContent,i);
        }
      }
      const warns=rc.filter(r=>r.severity==="warn").length;
      const recMeta=!rc.length?"None":(rc.length===1?"1 item":`${fi(rc.length)} items`)+(warns?` · ${fi(warns)} warn`:"");
      A(p,diagFold("recs","Recommendations",recMeta,recContent));
      const a=s.transcripts.metrics&&s.transcripts.metrics.cacheMissAttribution;
      if(a){
        const cacheTbl=tbl("Cause|Count#","Total:total|Plan:planModeSwitch|Model:modelSwitch|Model (Orchestrator):orchestratorHandoff|Model (Manual):manualModelSwitch|Retry:errorRetry|Slow:activeSlowGap|Idle:idleOrWaitGap|Wake:asyncWakeupFast|Prefix:fastReplicaOrPrefixMiss|Compact:compactionResets|Dilution:contextDilutionTurns".split("|").map(z=>{const[k,f]=z.split(":");return[k,fi(a[f])]}));
        A(p,diagFold("cache","Cache misses",`${fi(a.total)} total`,cacheTbl));
      }
      renderErrors(p,s);
      p.append(H("Slowest"),tbl("UTC|Tool|Surface|Total#|Verify#|Batch#|Emit#|OK",(u.slowest||[]).map(e=>[fz(e.tsMs),e.tool,e.surface,fm(e.totalUs),fm(e.verifyUs),fi(e.batchSize),fi(e.emittedBytes),bg(e.ok?"yes":"no",e.ok?"g":"r")])));
      if (!modalOpen && (nextFocus || hadFocus)) focusDiagnostic((target && $(target)) || $("t3"));
    },
    rTab=s=>({tools:rTools,models:rModels,sessions:rSess,diagnostics:rDiag})[S.tab](s),sTab=t=>{S.tab=t;Q(".tab-btn").forEach(x=>{const o=x.dataset.tab===t;x.classList.toggle("on",o);sa(x,"aria-selected",o+"")});["tools","models","sessions","diagnostics"].forEach((n,i)=>$("p"+i).hidden=n!==t);if(S.snap)rTab(S.snap)},ren=s=>{S.snap=s;$("btn-export-json").disabled=0;const t=s.transcripts.totals||{},u=s.telemetry.summary||{},m=s.savings.measuredDirect||{},d=s.savings.modeledTurnElimination||{},av=s.availableFilters||{};showWindow(s.window);const cf=d.confidence||"unavailable",cfl=cf[0].toUpperCase()+cf.slice(1),tg=s.timings||{},pr=s.scanProgress||{},wl=(s.window&&s.window.label)||"Window";for(const[k,v]of Object.entries({wb:wl,wb2:wl,kt:fc(t.totalTokens),kts:`${fi(t.sessions)} sess · ${fi(t.llmTurns)} turns`,kh:Math.round(N(t.cacheHitRate)*100)+"%",khs:`${fc(t.cacheReadTokens)} hit · ${fc(t.inputTokens)} in`,km:fi(m.tokensSaved),kmm:`${fi(u.calls)} calls · ${fx(m.compressionRatio)} · ${fi(m.roundTripsSaved)} RT · ${f1(m.concurrencySavedMs)}ms`,kmf:"Measured: "+(m.formula||""),koc:cfl,ko:`${fc(d.uncachedInputTokensFloor)} – ${fc(d.totalContextTokensCeiling)}`,kom:`${fi(d.avoidedTurnsEstimate)} avoided · ${f2(d.withTurnsPer10Ops)} vs ${f2(d.withoutTurnsPer10Ops)}/10`,kof:"Modeled: "+(d.formula||""),kan:s.savings.accountingNote||"",ftm:`t ${f1(tg.telemetryMs)} w ${f1(tg.walkMs)} p ${f1(tg.parseMs)} a ${f1(tg.aggregateMs)}ms · ${fi(pr.filesCached)}c/${fi(pr.filesParsed)}p`}))T(k,v);ps("fm",av.models,S.f.model,"All models");ps("fs",av.hostSurfaces,S.f.hostSurface,"All");ps("ft",av.tools,S.f.tool,"All tools");syncDd();rBreak(t);S.cMap=rUsage(s);rCal((S.win||S.defaultWin)==="all"||S.off?s:S.cal||s,S.cMap);rTab(s);const cn=s.conservation||{},cb=$("fc"),te=N(s.telemetry.telemetryReadErrors),sk=N(s.transcripts.skippedFilesCount),p2=[];if(te>0)p2.push(fi(te)+" err");if(sk>0)p2.push(fi(sk)+" skip");cb.className="pl mn "+(!cn.ok?"r":p2.length?"a":"g");cb.textContent=(cn.ok?`Conservation: 0 drift (${fi((cn.checks||[]).length)})`:`Drift: ${fi(cn.driftCount)}`)+(p2.length?` · Partial (${p2.join(",")})`:"");updateDot(s);const hTxt=S.off?"Offline":location.host||"127.0.0.1";T("host",hTxt);const ep0=q1(D,".ep");if(ep0)ep0.title=S.off?"Offline export":"Loopback: "+hTxt;syncStatus()},
    getSnap=async(q,signal)=>{
      let verifiedGen=-1;
      const stale={},
      isSnap=s=>isObj(s)&&isObj(s.window)&&isObj(s.telemetry)&&isObj(s.transcripts)&&isObj(s.savings),
      isHealth=h=>isObj(h)&&h.ok===true&&h.service==="agy-fast",
      checkAbort=()=>{if(signal.aborted)throw new Error("Aborted")},
      fresh=gen=>(checkAbort(),gen===S.healthGen),
      readJson=async(url,gen)=>{
        let r;
        try{r=await fetch(url,{cache:"no-store",signal})}
        catch(e){if(!fresh(gen))return stale;throw e}
        checkAbort();
        if(r.status===404){if(!fresh(gen))return stale;stopLive();throw new Error("HTTP 404")}
        if(!r.ok){if(!fresh(gen))return stale;throw new Error("HTTP "+r.status)}
        let j;
        try{j=await r.json()}
        catch(e){
          if(!fresh(gen))return stale;
          if(e instanceof SyntaxError||e?.name==="SyntaxError")return null;
          throw e;
        }
        checkAbort();
        return j;
      },
      verifyHealth=async(gen,commit)=>{
        const h=await readJson("/api/health",gen);
        if(h===stale||!fresh(gen))return 0;
        if(!isHealth(h)){stopLive();throw new Error("Incompatible dashboard server")}
        if(commit){S.verified=1;verifiedGen=gen}
        return 1;
      };
      for(let tries=0;tries<8;tries++){
        if(!S.verified&&!await verifyHealth(S.healthGen,1))continue;
        checkAbort();
        if(!S.verified)continue;
        const gen=S.healthGen,s=await readJson("/api/snapshot"+(q?"?"+q:""),gen);
        checkAbort();
        if(s===stale)continue;
        if(isSnap(s))return s;
        if(!fresh(gen))continue;
        if(verifiedGen===gen||await verifyHealth(gen,0))throw new Error("Invalid snapshot JSON");
      }
      throw new Error("Stream reconnecting");
    },
    isObj=x=>!!x&&typeof x==="object"&&!Array.isArray(x),
    // Only a user selection may set S.win. Adding days to a request discards the server's
    // original --since and --until, even when the number of days matches a preset.
    showWindow=w=>{
      const sel=$("wsel");
      if(!S.win&&w){
        const preset={1:"24h",7:"7d",30:"30d"}[w.days];
        S.defaultWin=w.untilMs!=null?"":preset||(w.days==null&&w.sinceMs==null?"all":"");
        const custom=[...sel.options].find(o=>o.value==="");
        if(S.defaultWin)custom?.remove();
        else{
          const label=w.untilMs!=null?"Custom range":w.label||"Custom range";
          if(custom)custom.text=label;else A(sel,new Option(label,""));
        }
      }
      sel.value=S.win||S.defaultWin;
    },
    // Keep a single deadline across events and hidden tabs. A new selection cancels the old
    // request, but its replacement waits for that request to settle, including the body read.
    refresher=(load,delay)=>{
      let id=0,active=null,due=null,timer=0,wait=500;
      const now=()=>performance.now(),
      plan=()=>{
        clearTimeout(timer);
        if(due===null||active||D.hidden)return;
        if(due<=now())run();else timer=setTimeout(run,due-now());
      },
      cancel=()=>{
        id++;due=null;clearTimeout(timer);
        active?.abort();
      },
      run=async()=>{
        if(D.hidden)return;
        const mine=id,current=()=>mine===id,controller=new AbortController();
        due=null;active=controller;
        const deadline=setTimeout(()=>controller.abort(),12e4);
        const ok=await load(current,controller.signal).then(()=>true,()=>false);
        clearTimeout(deadline);active=null;
        if(current()){
          if(ok){wait=500;if(due!==null)due=now()+delay}
          else{due=now()+wait;wait=Math.min(wait*2,1e4)}
        }
        plan();
      };
      return{
        cancel,
        start(){cancel();wait=500;due=now();plan()},
        mark(){due??=now()+delay;plan()},
        wake(){wait=500;if(due!==null)due=Math.min(due,now()+delay);plan()}
      };
    },
    feed=refresher(async(current,signal)=>{
      try{
        const s=await getSnap(qs(),signal);
        if(current()){
          S.feedErr=0;
          if(S.verified)er("");
          ren(s);syncCal();
        }
      }catch(e){
        if(current()){S.feedErr=1;er(e.message||e+"");syncStatus()}
        throw e;
      }
    },150),
    // The calendar covers all time, whatever the window is. That costs several times more than the
    // page, so it loads after the page, and then at most once a minute while the data changes.
    calFeed=refresher(async(current,signal)=>{
      const c=await getSnap(S.calKey,signal);
      if(current()){S.cal=c;if(S.snap)rCal(c,S.cMap)}
    },6e4),
    calKey=()=>(S.win||S.defaultWin)==="all"?"":qs("all"),
    clearCal=()=>{calFeed.cancel();S.calKey="";S.cal=null},
    syncCal=()=>{
      const k=calKey();
      if(!k){if(S.calKey)clearCal();return}
      if(k===S.calKey){calFeed.mark();return}
      S.calKey=k;calFeed.start();
    },
    // Any SSE error marks the stream lost until onopen fires on the active EventSource, so
    // health checks completed while disconnected or reconnecting cannot vouch for a new listener.
    liveConnected=()=>!S.stopped&&S.verified&&!S.streamLost&&(!S.es||S.es.readyState===EventSource.OPEN),
    syncStatus=()=>{
      if(S.off){pg(null,"ready");st("offline","Offline export");return}
      if(S.stopped||S.feedErr){pg(null,"ready");st("error","Disconnected");return}
      if(S.streamLost){pg(null,"ready");st("error","Reconnecting…");return}
      if(!liveConnected()||!S.snap){pg(null,"ready");st("error","Connecting…");return}
      const s=S.snap,sc=s.transcriptStatus==="scanning"&&!(s.scanProgress&&s.scanProgress.done);
      pg(s.scanProgress,sc?"scanning":"ready");
      st(sc?"scanning":"live",sc?"Scanning":"Live · SSE");
    },
    unverify=()=>{S.verified=0;S.healthGen++},
    closeStream=()=>{
      clearTimeout(S.streamRetry);S.streamRetry=0;
      S.es?.close();S.es=null;
    },
    stopLive=()=>{
      S.stopped=1;S.feedErr=0;S.streamLost=0;unverify();
      closeStream();feed.cancel();clearCal();
      syncStatus();
      er("Live updates stopped. Reopen the dashboard.");
    },
    con=()=>{
      if(S.stopped||typeof EventSource==="undefined")return;
      if(S.streamLost)unverify();
      closeStream();
      const q=qs(),es=S.es=new EventSource("/api/events"+(q?"?"+q:""));
      on(es,"progress",e=>{if(S.es!==es||!liveConnected()||!S.snap||S.feedErr)return;try{const p=JSON.parse(e.data);if(!isObj(p))return;S.snap.scanProgress=p;S.snap.transcriptStatus=p.done?"ready":"scanning";syncStatus()}catch{}});
      // The server sends this for each connection too. So a reconnect also refreshes the page when a
      // new server process reports the same version numbers as the old one.
      on(es,"versions",()=>{if(S.es===es)feed.mark()});
      es.onopen=()=>{
        if(S.es!==es)return;
        if(S.streamLost){S.streamLost=0;unverify()}
        if(!S.verified)feed.mark();
        feed.wake();
        if(liveConnected()&&S.snap&&!S.feedErr)er("");
        syncStatus();
      };
      es.onerror=()=>{
        if(S.es!==es)return;
        S.streamLost=1;unverify();
        syncStatus();
        // A full subscriber pool returns 503. EventSource stops retrying then,
        // but the snapshot endpoint can still refresh or detect a server change.
        if(es.readyState===EventSource.CLOSED){
          feed.mark();
          clearTimeout(S.streamRetry);
          S.streamRetry=setTimeout(con,1e4);
        }
      };
    },
    go=()=>{
      if(S.off)return;
      if(S.calKey&&S.calKey!==calKey())clearCal();
      S.stopped=0;S.feedErr=0;S.snap=null;$("btn-export-json").disabled=1;for(const[id,k]of FS)$(id).value=S.f[k]||"";$("wsel").value=S.win||S.defaultWin;syncDd();con();syncStatus();feed.start();
    },bind=()=>{
      bindSidebar();
      bindIssueDialog();
      bindClearDialog();
      if (!$("agy-fast-snapshot")) {
        const saved = Number(LS(errorKey));
        if (Number.isSafeInteger(saved) && saved > 0 && saved <= Date.now()) errorView.through = saved;
      }
      on(D,"visibilitychange",()=>{feed.wake();calFeed.wake()});
      on($("wsel"),"change",e=>{S.win=e.target.value;go()});for(const[id,k]of FS)on($(id),"change",e=>{S.f[k]=e.target.value||"";go()});Q(".mb").forEach(b=>on(b,"click",()=>{S.mode=b.dataset.m;Q(".mb").forEach(x=>x.classList.toggle("on",x===b));if(S.snap)rUsage(S.snap)}));on($("btn-reset"),"click",()=>{S.win="7d";S.f={};S.q="";$("ss").value="";go()});on($("btn-theme"),"click",()=>{const n=isDk()?"light":"dark";sa(D.documentElement,"data-theme",n);LS("agy_fast_theme",n);synT()});on($("btn-export-json"),"click",()=>{if(!S.snap)return;const u=URL.createObjectURL(new Blob([JSON.stringify(S.snap,null,2)],{type:"application/json"})),a=el("a");a.href=u;a.download="agy-fast.json";A(D.body,a);a.click();a.remove();URL.revokeObjectURL(u)});on($("ss"),"input",e=>{S.q=e.target.value||"";if(S.snap)rSess(S.snap)});Q(".tab-btn").forEach(b=>on(b,"click",()=>sTab(b.dataset.tab||"tools")));Q("[data-ic]").forEach(e=>{const g=sv("svg",{viewBox:"0 0 24 24"});A(g,sv("path",{d:IC[+e.dataset.ic]||IC[0]}));A(e,g)});Q(".nb").forEach(b=>on(b,"click",()=>{const k=b.dataset.nav||"ov";Q(".nb").forEach(x=>x.classList.toggle("on",x===b));T("cv",b.textContent.trim());if("ov us cn hb".split(" ").includes(k))$(k).scrollIntoView({behavior:"smooth",block:"start"});else{sTab(k);$("ip").scrollIntoView({behavior:"smooth",block:"start"})}}));Q("select.sel").forEach(mkDd);on(D,"click",e=>{if(!e.target.closest||!e.target.closest(".dd"))clsDd()})},boot=()=>{const st0=LS("agy_fast_theme");if(st0==="dark"||st0==="light")sa(D.documentElement,"data-theme",st0);synT();bind();const e=$("agy-fast-snapshot");if(e){S.off=1;try{const s=JSON.parse(e.textContent);const g0=q1(D,".bm svg");if(g0){const c0=g0.cloneNode(1),lk=el("link");sa(c0,"xmlns",NS);lk.rel="icon";lk.type="image/svg+xml";lk.href="data:image/svg+xml,"+encodeURIComponent(new XMLSerializer().serializeToString(c0));A(D.head,lk)}if(s.filters){for(const[,k]of FS)S.f[k]=s.filters[k]||"";$("fk").value=S.f.sessionKind;$("fts").value=S.f.telemetrySurface}Q("#wsel,.controls select,#btn-reset").forEach(x=>{x.disabled=1;x.title="Offline snapshot"});ren(s)}catch(x){st("error","Bad snapshot");er("Bad snapshot: "+(x.message||x))}return}$("btn-export-json").disabled=1;con();syncStatus();feed.start()};D.readyState==="loading"?on(D,"DOMContentLoaded",boot):boot()})();