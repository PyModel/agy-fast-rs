(()=>{"use strict";const NS=["http","://www.w3.org/2000/svg"].join(""),D=document,$=i=>D.getElementById(i),Q=s=>D.querySelectorAll(s),T=(i,x)=>{$(i).textContent=x},N=x=>+x||0,on=(e,t,f)=>e.addEventListener(t,f),sa=(e,k,v)=>e.setAttribute(k,v),q1=(e,s)=>e.querySelector(s),A=(p,c)=>p.appendChild(c),H=x=>el("h3","sh",x),PAL="0 1 2 3 4 5 6".split(" ").map(i=>"var(--p"+i+")"),WD="Mon Tue Wed Thu Fri Sat Sun".split(" "),IC=["M3 3h8v8H3zm10 0h8v5h-8zm0 7h8v11h-8zM3 13h8v8H3z","M4 19h16M7 16V9m5 7V5m5 11v-4","M4 4h4v4H4zm6 0h4v4h-4zm6 0h4v4h-4zM4 10h4v4H4zm6 0h4v4h-4zm6 0h4v4h-4zM4 16h4v4H4zm6 0h4v4h-4zm6 0h4v4h-4z","M3 12h4l3-7 4 14 3-7h4","M4 7h16M4 12h16M4 17h10","m12 3 9 5-9 5-9-5 9-5Zm-9 9 9 5 9-5M3 16l9 5 9-5","M4 5h16v11H8l-4 3V5z","M12 4 3 20h18L12 4Zm0 6v4m0 3h.01"],FS="fm:model|fs:hostSurface|fk:sessionKind|ft:tool|fts:telemetrySurface".split("|").map(x=>x.split(":")),LS=(k,v)=>{try{return v===undefined?localStorage.getItem(k):localStorage.setItem(k,v)}catch{return null}},fD=(k,o)=>new Date(k+"T00:00:00Z").toLocaleDateString("en-US",{timeZone:"UTC",...o}),fdS=k=>fD(k,{month:"short",day:"numeric",year:"numeric"}),fdL=k=>fD(k,{weekday:"long",month:"long",day:"numeric",year:"numeric"}),S={snap:null,cal:null,calKey:"",cMap:{},off:0,win:"",defaultWin:"",mode:"tokens",f:{},tab:"tools",q:"",sk:"lastTsMs",sd:"desc",day:"",es:null},clr=n=>{while(n.firstChild)n.removeChild(n.firstChild)},el=(t,c,x)=>{const n=D.createElement(t);if(c)n.className=c;if(x!=null)n.textContent=x+"";return n},sv=(t,a)=>{const n=D.createElementNS(NS,t);for(const[k,v]of Object.entries(a))sa(n,k,v+"");return n},rc=(g,a)=>A(g,sv("rect",a)),tx=(g,x,y,t,c,a)=>{const l=sv("text",{x,y,class:c||"ca"});if(a)sa(l,"text-anchor",a);l.textContent=t;A(g,l)},bg=(x,c)=>el("span","bg"+(c?" "+c:""),x),mv=(e,c,r)=>{sa(e,"x",27+c*17);sa(e,"y",17+r*17)},fi=n=>Number.isFinite(N(n))?Math.round(N(n)).toLocaleString("en-US"):"0",fc=n=>{const v=N(n),a=Math.abs(v);return a>=1e9?(v/1e9).toFixed(1)+"B":a>=1e6?(v/1e6).toFixed(1)+"M":a>=1e3?(v/1e3).toFixed(1)+"K":""+Math.round(v)},fp=r=>(N(r)*100).toFixed(1)+"%",ch=r=>r==null?"-":fp(r),fm=u=>(N(u)/1e3).toFixed(2)+" ms",f2=x=>N(x).toFixed(2),f1=x=>N(x).toFixed(1),fx=x=>f2(x||1)+"x",fz=m=>m?new Date(N(m)).toISOString().replace("T"," ").slice(0,19)+"Z":"—",sm=(a,k)=>fi(a.reduce((z,x)=>z+N(x[k]),0)),tok=x=>[x.llmTurns,x.inputTokens,x.cacheReadTokens,x.outputTokens,x.totalTokens,x.estimatedThinkingTokens].map(fi),qs=w0=>{const p=new URLSearchParams(),w=w0===undefined?S.win:w0;if(w)p.set("days",{"24h":1,"7d":7,"30d":30}[w]||w);for(const[k,v]of Object.entries(S.f))if(v)p.set(k,v);return p+""},isDk=()=>{const a=D.documentElement.getAttribute("data-theme");return a?a==="dark":!!(window.matchMedia&&matchMedia("(prefers-color-scheme:dark)").matches)},synT=()=>{const b=$("btn-theme"),d=isDk();sa(b,"aria-pressed",d+"");b.title=d?"Light":"Dark"},st=(k,x)=>{const e=$("st");e.className="pl "+({live:"g",scanning:"b",offline:"a",error:"r"}[k]||"");clr(e);e.append(el("span","dt"),D.createTextNode(x))},er=m=>{const b=$("eb");b.hidden=!m;b.textContent=m||""},pg=(p,s)=>{const b=$("sb");if(!p||p.done||s==="ready"||S.off){b.hidden=1;return}b.hidden=0;const t=N(p.totalFiles),c=N(p.scannedFiles);T("sl",t>0?`Scanning (${fi(p.filesCached)}c)…`:"Discovering…");T("snb",`${fi(c)}/${fi(t)}`);sa($("sbf"),"width",t>0?Math.min(1e3,Math.round(c/t*1e3)):40)},ps=(id,xs,cur,lbl)=>{const e=$(id),v=cur||"",sn=new Set([""]);clr(e);A(e,new Option(lbl,""));for(const x of xs||[])if(!sn.has(x)){sn.add(x);A(e,new Option(x,x))}if(v&&!sn.has(v))A(e,new Option(v,v));e.value=v;updDd(e)},clsDd=ex=>{Q(".dd.open").forEach(w=>{if(w!==ex){w.classList.remove("open");const t=q1(w,".ddt"),m=q1(w,".ddm");if(t)sa(t,"aria-expanded","false");if(m)m.hidden=1}})},updDd=sel=>{const w=sel._dd;if(!w)return;const b=q1(w,".ddt"),l=q1(w,".ddl"),m=q1(w,".ddm");b.disabled=sel.disabled;b.title=sel.title||"";const os=[...sel.options],cu=os.find(o=>o.value===sel.value)||os[0];l.textContent=cu?cu.text:"";clr(m);os.forEach(o=>{const s=cu?o===cu:0,bt=el("button","ddo"),k=el("span","ddk");bt.type="button";sa(bt,"role","option");sa(bt,"aria-selected",s+"");if(s){const g=sv("svg",{viewBox:"0 0 16 16","aria-hidden":"true"});A(g,sv("path",{d:"M3.5 8.5 6.5 11.5 12.5 4.5"}));A(k,g)}bt.append(k,el("span","",o.text));on(bt,"click",()=>{const cg=sel.value!==o.value;sel.value=o.value;clsDd();b.focus();if(cg)sel.dispatchEvent(new Event("change"));else updDd(sel)});A(m,bt)})},syncDd=()=>{Q("select.sel").forEach(updDd)},mkDd=sel=>{if(sel._dd)return;const w=el("span","dd");sel.parentNode.insertBefore(w,sel);A(w,sel);sel.classList.add("sel-n");sel.tabIndex=-1;sa(sel,"aria-hidden","true");const b=el("button","ddt"),l=el("span","ddl"),c=sv("svg",{viewBox:"0 0 16 16",class:"ddc","aria-hidden":"true"});A(c,sv("path",{d:"M4 6l4 4 4-4"}));b.type="button";sa(b,"aria-haspopup","listbox");sa(b,"aria-expanded","false");const al=sel.getAttribute("aria-label"),ab=sel.getAttribute("aria-labelledby");if(al)sa(b,"aria-label",al);if(ab)sa(b,"aria-labelledby",ab);b.append(l,c);const m=el("div","ddm");sa(m,"role","listbox");m.hidden=1;w.append(b,m);sel._dd=w;on(b,"click",e=>{e.stopPropagation();if(b.disabled)return;const op=!w.classList.contains("open");clsDd(w);if(op){w.classList.toggle("ddr",b.getBoundingClientRect().left+Math.max(b.offsetWidth,180)>window.innerWidth-16);w.classList.add("open");sa(b,"aria-expanded","true");m.hidden=0;const s0=q1(m,'.ddo[aria-selected="true"]')||q1(m,".ddo");if(s0)s0.focus()}else{w.classList.remove("open");sa(b,"aria-expanded","false");m.hidden=1}});on(w,"keydown",e=>{if(!w.classList.contains("open"))return;if(e.key==="Escape"){e.preventDefault();clsDd();b.focus();return}if(e.key==="ArrowDown"||e.key==="ArrowUp"){e.preventDefault();const os=[...m.querySelectorAll(".ddo")];if(!os.length)return;const ix=os.indexOf(D.activeElement),nx=e.key==="ArrowDown"?(ix+1)%os.length:(ix<=0?os.length-1:ix-1);os[nx].focus()}});updDd(sel)},rBreak=t=>{const g=$("cs"),lg=$("tblg");clr(g);clr(lg);const tot=N(t.totalTokens),sg=[["Input",t.inputTokens,"var(--ti)"],["Output",t.outputTokens,"var(--to)"],["Cache read",t.cacheReadTokens,"var(--tc)"]];if(tot>0){let x=0;const cp=sv("clipPath",{id:"cp0"});rc(cp,{width:960,height:16,rx:8});A(g,cp);const gg=sv("g",{"clip-path":"url(#cp0)"});for(const[,v,c]of sg){const n=N(v);if(n>0){const w=n/tot*960;rc(gg,{x:f2(x),width:f2(Math.max(2,w)),height:16,fill:c,stroke:"var(--s)","stroke-width":1.5});x+=w}}A(g,gg)}else rc(g,{width:960,height:16,rx:8,class:"tk"});for(const[lb,v,c]of[...sg,["Thinking (in out)",t.estimatedThinkingTokens,"var(--tt)"]]){const i=el("span","lgi"),d=el("i","ld");d.style.background=c;i.append(d,D.createTextNode(lb+" "),el("strong","mn",fc(v)),D.createTextNode(" "+fp(tot>0?N(v)/tot:0)));A(lg,i)}},srcP=(b,m)=>{const s=m?b.byToolSaved:b.bySurface,e=s?Object.entries(s):[];if(e.length)return e;const v=m?N(b.telemetryTokensSaved):N(b.totalTokens);return v>0?[[m?"Direct":"Total",v]]:[]},rUsage=s=>{const box=$("tc"),lg=$("ul"),cap=$("tt");clr(box);clr(lg);const xs=s.timeSeries||[],m=S.mode==="saved";if(!xs.length){A(box,el("div","em","No data."));cap.textContent="";return{}}const tt={};for(const b of xs)for(const[k,v]of srcP(b,m))tt[k]=(tt[k]||0)+N(v);const sr=Object.entries(tt).sort((a,b)=>b[1]-a[1]||a[0].localeCompare(b[0])),ks=sr.slice(0,6).map(x=>x[0]),ser=sr.length>6?[...ks,"Other"]:ks,cm={};let gi=0;ser.forEach((k,i)=>cm[k]=m?PAL[i%PAL.length]:k==="CLI"?PAL[0]:PAL[1+(gi++%(PAL.length-1))]);const mx=Math.max(1,...xs.map(b=>m?N(b.telemetryTokensSaved):N(b.totalTokens))),g=sv("svg",{viewBox:"0 0 980 248",role:"img","aria-label":"Usage"});for(const r of[0,.5,1]){const y=14+206*(1-r);A(g,sv("line",{x1:54,y1:f2(y),x2:968,y2:f2(y),stroke:"var(--b)"}));tx(g,46,f2(y+4),fc(mx*r),"ca","end")}const st=914/xs.length,bw=Math.max(4,Math.min(34,st*.72));xs.forEach((b,i)=>{const bm={};for(const[k,v]of srcP(b,m)){const tk=ks.includes(k)?k:"Other";bm[tk]=(bm[tk]||0)+N(v)}const cx=54+i*st+st/2,pt=ser.map(k=>[k,bm[k]||0]).filter(p=>p[1]>0);let y=220;pt.forEach(([k,v],j)=>{const h=Math.max(2,v/mx*206),gp=j?1:0;y-=h;rc(g,{x:f2(cx-bw/2),y:f2(y),width:f2(bw),height:f2(Math.max(1.5,h-gp)),rx:j===pt.length-1?2.5:0,fill:cm[k],stroke:"none"})});if(!i||i===xs.length-1||(xs.length>4&&i===xs.length>>1)){const r=b.bucket+"";tx(g,f2(cx),242,r.length===10?fdS(r):r.slice(5,13)+"Z","ca",!i?"start":i===xs.length-1?"end":"middle")}const h=sv("rect",{x:f2(54+i*st),y:14,width:f2(st),height:206,class:"ch"});on(h,"mouseenter",()=>cap.textContent=`${b.bucket} · ${m?fi(b.telemetryTokensSaved)+" saved":fi(b.totalTokens)+" tok"}`+(pt.length?" · "+pt.map(([k,v])=>`${k}: ${fc(v)}`).join(", "):""));A(g,h)});A(box,g);ser.forEach(k=>{const b=el("button","lgi"),d=el("i","ld"),fk=m?"tool":"hostSurface";d.style.background=cm[k];b.type="button";k!=="Other"&&!S.off?(b.classList.toggle("off",!!S.f[fk]&&S.f[fk]!==k),on(b,"click",()=>{S.f[fk]=S.f[fk]===k?"":k;go()})):b.disabled=1;b.append(d,D.createTextNode(k));A(lg,b)});return cm},rCal=(cal,cm)=>{const mp={};for(const b of(cal&&cal.timeSeries)||[]){const k=(b.bucket+"").slice(0,10);if(!/^\d{4}-\d\d-\d\d$/.test(k))continue;const d=mp[k]||(mp[k]={t:0,s:0,n:0,f:{}});d.t+=N(b.totalTokens);d.s+=N(b.telemetryTokensSaved);d.n+=N(b.llmTurns);for(const[sk,v]of Object.entries(b.bySurface||{}))d.f[sk]=(d.f[sk]||0)+N(v)}const ks=Object.keys(mp).sort(),eMs=ks.length?Date.parse(ks[ks.length-1]+"T00:00:00Z"):Date.now(),eD=(new Date(eMs).getUTCDay()+6)%7,sMs=eMs-(364+eD)*864e5,ds=[],wd=[0,0,0,0,0,0,0];let act=0,bst=0,rn=0,tD=0,bg0={k:"",t:0,n:0};for(let i=0;i<=364+eD;i++){const dt=new Date(sMs+i*864e5),k=dt.toISOString().slice(0,10),d=mp[k],v=d?d.t:0;ds.push({k,dt,v});if(v>0){act++;if(++rn>bst)bst=rn;wd[(dt.getUTCDay()+6)%7]+=v;tD+=v;if(v>bg0.t)bg0={k,t:v,n:d.n}}else rn=0}let cur=0;for(let i=ds.length-1;i>=0;i--){if(ds[i].v>0)cur++;else if(i<ds.length-1)break}const nz=ds.filter(x=>x.v>0).map(x=>x.v).sort((a,b)=>a-b),q=p=>nz.length?nz[Math.min(nz.length-1,Math.floor(nz.length*p))]:1,q1=q(.25),q2=q(.5),q3=q(.8),lv=v=>v<=0?0:v<=q1?1:v<=q2?2:v<=q3?3:4,l3=ds.slice(-30),lt=l3.reduce((a,x)=>a+x.v,0),pt=ds.slice(-60,-30).reduce((a,x)=>a+x.v,0),la=l3.filter(x=>x.v>0).length;for(const[k,v]of Object.entries({cad:`${fi(act)} active days`,kst:`${fi(cur)} days`,ksts:`Longest ${fi(bst)} days`,kp:fc(lt),kps:pt>0?`${lt>=pt?"↑":"↓"} ${Math.abs(Math.round((lt-pt)/pt*100))}% vs prior 30d`:`${la}/30 active`,ka:fc(la>0?lt/la:0),kas:`${la}/30 active`}))T(k,v);if(!S.day||!ds.some(x=>x.k===S.day))S.day=ks.length?ks[ks.length-1]:ds[ds.length-1].k;const hm=$("hm");clr(hm);const g=sv("svg",{viewBox:"0 0 933 141",role:"img","aria-label":"Heatmap"});let pm=-1;for(let c=0;c<53&&c*7<ds.length;c++){const dt=ds[c*7].dt,m=dt.getUTCMonth();if(m!==pm){pm=m;tx(g,28+c*17,12,dt.toLocaleDateString("en-US",{month:"short",timeZone:"UTC"}))}}for(const[r,lb]of[[0,"Mo"],[2,"We"],[4,"Fr"],[6,"Su"]])tx(g,0,29+r*17,lb);const sh=k=>{const d=mp[k];T("hml",`${fdS(k)} · ${d?fc(d.t):"0"}`);T("hmd",fdL(k));T("hmv",d?fc(d.t):"0");T("hms",d?`tok · ${fc(d.s)} saved · ${fi(d.n)} turns`:"none");const hp=$("hmp");clr(hp);if(d)Object.entries(d.f).sort((a,b)=>b[1]-a[1]).slice(0,4).forEach(([sf,v],i)=>{const it=el("span","hpc"),sq=el("i");sq.style.background=cm[sf]||(sf==="CLI"?PAL[0]:PAL[1+(i%(PAL.length-1))]);it.append(sq,D.createTextNode(sf+" "),el("strong","mn",fc(v)));A(hp,it)})},sl=sv("rect",{width:16,height:16,rx:3.5,class:"hsel"});ds.forEach((x,i)=>{const c=Math.floor(i/7),r=i%7,e=sv("rect",{x:28+c*17,y:18+r*17,width:14,height:14,rx:3,fill:`var(--h${lv(x.v)})`,class:"hc"});if(x.k===S.day)mv(sl,c,r);on(e,"mouseenter",()=>T("hml",`${fdS(x.k)} · ${fc(x.v)}`));on(e,"click",()=>{S.day=x.k;mv(sl,c,r);sh(x.k)});A(g,e)});A(g,sl);A(hm,g);sh(S.day);const mxW=Math.max(1,...wd),pI=wd.indexOf(mxW);T("hpd",tD>0?fD("2024-01-0"+(pI+1),{weekday:"long"}):"—");T("hpds",tD>0?`${fc(mxW)} · ${Math.round(mxW/tD*100)}% of total`:"No data");T("hbd",bg0.t>0?fc(bg0.t)+" tokens":"—");T("hbds",bg0.t>0?`${fdS(bg0.k)} · ${fi(bg0.n)} turns`:"No data");const hbc=$("hbc");clr(hbc);const hg=sv("svg",{viewBox:"0 0 920 185",role:"img","aria-label":"Weekdays"}),gw=920/7;wd.forEach((v,i)=>{const h=Math.max(4,v/mxW*125),cx=gw*i+gw/2,pk=i===pI&&v>0;tx(hg,f2(cx),f2(142-h),fc(v),pk?"cb":"ca","middle");rc(hg,{x:f2(cx-28),y:f2(150-h),width:56,height:f2(h),rx:5,fill:pk?"var(--hp)":"var(--hb)",stroke:"none"});tx(hg,f2(cx),172,WD[i],pk?"cb":"ca","middle")});A(hbc,hg)},tbl=(sp,rs,f0,os)=>{const hd=sp.split("|").map(x=>{const[l,sk]=x.split(":");return[l.replace(/[#~]$/,""),l.endsWith("#"),sk,l.endsWith("~")]}),w=el("div","ts"),t=el("table"),th=el("thead"),hr=el("tr"),tb=el("tbody"),rw=(a,f)=>{const r=el("tr");a.forEach((v,i)=>{const c=el("td",hd[i][1]?"num":!f&&hd[i][3]?"wrap":"");v instanceof Node?A(c,v):c.textContent=v==null?"":v+"";A(r,c)});return r};hd.forEach(h=>{const e=el("th",h[1]?"num":"");if(h[2]&&os){const b=el("button","sbtn",h[0]+(S.sk===h[2]?S.sd==="asc"?" ↑":" ↓":""));b.type="button";on(b,"click",()=>os(h[2]));A(e,b)}else e.textContent=h[0];A(hr,e)});A(th,hr);A(t,th);if(!rs.length){const r=el("tr"),c=el("td","em","No rows.");c.colSpan=hd.length;A(r,c);A(tb,r)}else rs.forEach(x=>A(tb,rw(x)));A(t,tb);if(f0){const tf=el("tfoot");A(tf,rw(f0,1));A(t,tf)}A(w,t);return w},rTools=s=>{const p=$("p0");clr(p);const u=s.telemetry.summary||{},ts=u.byTool||[],sr=s.telemetry.sources||[];p.append(H("Per-tool telemetry"),tbl("Tool|Calls#|Errors#|p50#|p95#|Batch#|Saved#|Comp.#|Cache#|RT#",ts.map(x=>[x.tool,fi(x.calls),fi(x.errors),fm(x.p50Us),fm(x.p95Us),f2(x.avgBatchSize),fi(x.tokensSaved),fx(x.compressionRatio),ch(x.cacheHitRate),fi(x.roundTripsSaved)]),["Total",fi(u.calls),fi(u.errors),"—","—","—",fi(u.tokensSaved),fx(u.overallCompressionRatio),ch(u.cacheHitRate),fi(u.roundTripsSaved)]),H("Telemetry stores"),tbl("Store|Calls#|Errors#|Bytes#",sr.map(x=>[x.label,fi(x.calls),fi(x.errors),fi(x.storageBytes)]),["Total",sm(sr,"calls"),sm(sr,"errors"),sm(sr,"storageBytes")]));const sp=s.transcripts.usageSplit;if(!sp)return;const bs=[["Overall",sp.overall],["Without",sp.withoutAgyFast],["With agy-fast",sp.withAgyFast]],bk=sp.bySessionKind;if(bk)for(const k of["main","subagent","swarm"])bs.push([k+" (w/o)",bk[k].withoutAgyFast],[k+" (w/)",bk[k].withAgyFast]);p.append(H("With vs without agy-fast"),tbl("Cohort|Sess#|Turns#|Ops#|/10#|Ctx#|Cache#|Pack#",bs.map(([n,m])=>[n,fi(m.sessions),fi(m.llmTurns),fi(m.totalLogicalOps),f2(m.turnsPer10LogicalOps),fi(m.avgContextTokens),fp(m.avgCacheHitRate),f2(m.avgAgyFastPacking)+"x"])))},rModels=s=>{const p=$("p1");clr(p);const t=s.transcripts.totals||{};for(const[l,c,k,ss]of[["model","Model","byModel","—"],["surface","Surface","bySurface",fi(t.sessions)],["kind","Kind","bySessionKind",fi(t.sessions)]])p.append(H("By "+l),tbl(c+"|Sess#|Turns#|Input#|Cache#|Output#|Total#|Think#|Hit#|agy-fast#",(s.transcripts[k]||[]).map(x=>[x.model||x.surface||x.kind,fi(x.sessions),...tok(x),fp(x.cacheHitRate),fi(x.agyFastCalls)]),["Total",ss,...tok(t),fp(t.cacheHitRate),fi(t.agyFastCalls)]))},rSess=s=>{const w=$("stw");clr(w);const q=S.q.trim().toLowerCase(),ls=(s.transcripts.sessions||[]).filter(x=>!q||[x.sessionId,x.surface,x.kind,...(x.models||[])].join(" ").toLowerCase().includes(q)),ml=S.sd==="asc"?1:-1,k=S.sk;ls.sort((a,b)=>(typeof a[k]==="string"||typeof b[k]==="string")?(a[k]||"").localeCompare(b[k]||"")*ml:(N(a[k])-N(b[k]))*ml);const sh=ls.slice(0,250);T("scl",ls.length>sh.length?`${fi(sh.length)}/${fi(ls.length)}`:`${fi(ls.length)} sess`);A(w,tbl("Session:sessionId|Surface:surface|Kind:kind|UTC:lastTsMs|Models|Turns#:llmTurns|Input#:inputTokens|Cache#:cacheReadTokens|Out#:outputTokens|Total#:totalTokens|Think#:estimatedThinkingTokens|agy#:agyFastCalls|Pack#:avgPacking|Hit#:cacheHitRate",sh.map(x=>[x.sessionId,x.surface,bg(x.kind,{swarm:"b",subagent:"g"}[x.kind]||""),fz(x.lastTsMs),(x.models||[]).slice(0,2).join(", "),...tok(x),fi(x.agyFastCalls),f2(x.avgPacking)+"x",fp(x.cacheHitRate)]),null,c=>{S.sk===c?S.sd=S.sd==="asc"?"desc":"asc":(S.sk=c,S.sd="desc");if(S.snap)rSess(S.snap)}))},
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
      toggle.title = alert ? tip + " — diagnostics alert" : tip;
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
    visibleErrors = u => (u.recentErrors || []).filter(e => !errorView.through || e.tsMs > errorView.through),
    updateDot = s => {
      const u = s.telemetry.summary || {};
      const pending = u.recentErrors?.length ? visibleErrors(u).length : N(u.errors);
      const alert = !!(pending || N(s.telemetry.telemetryReadErrors) || N(s.transcripts.skippedFilesCount));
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
      heading.append(H("Errors"), actions);
      if (errorView.through) {
        const restore = el("button", "bq", "Show all errors");
        restore.type = "button";
        restore.id = "restore-errors";
        on(restore, "click", e => change(0, p.contains(D.activeElement) || e.detail === 0));
        actions.append(el("span", "ry", "Hidden through " + fz(errorView.through)), restore);
      }
      if (latest > 0) {
        const clear = el("button", "bt", "Clear old errors");
        clear.type = "button";
        clear.id = "clear-errors";
        clear.title = "Hide errors through the latest row across all filters. Keep telemetry and totals.";
        on(clear, "click", e => change(latest, p.contains(D.activeElement) || e.detail === 0));
        actions.append(clear);
      }
      p.append(heading, errors.length ? tbl("UTC|Code|Tool|Surface|Dur#|Summary~",
        errors.map(e => [fz(e.tsMs), bg(e.errorCode,"r"), e.tool, e.surface, fm(e.totalUs), e.errorSummary]))
        : el("div", "em", errorView.through ? "No new errors. Telemetry and totals are unchanged." : "No errors."));
    },
    rDiag=(s, nextFocus)=>{
      const p=$("p3"), hadFocus = p.contains(D.activeElement), target = nextFocus || (hadFocus ? D.activeElement.id : "");
      clr(p);const u=s.telemetry.summary||{},rc=s.recommendations||[];p.append(H("Recommendations"));if(!rc.length)A(p,el("div","em","None."));else{const l=el("div","rl");for(const r of rc){const wn=r.severity==="warn",i=el("div","ri"+(wn?" rw":"")),hd=el("div","rt");hd.append(bg(r.severity,wn?"a":"b"),el("span","",r.id+" — "+r.evidence));i.append(hd,el("code","rc",r.command),el("p","ry",r.rationale));A(l,i)}A(p,l)}const a=s.transcripts.metrics&&s.transcripts.metrics.cacheMissAttribution;if(a)p.append(H("Cache misses"),tbl("Cause|Count#","Total:total|Plan:planModeSwitch|Model:modelSwitch|Retry:errorRetry|Slow:activeSlowGap|Idle:idleOrWaitGap|Wake:asyncWakeupFast|Prefix:fastReplicaOrPrefixMiss|Compact:compactionResets|Dilution:contextDilutionTurns".split("|").map(z=>{const[k,f]=z.split(":");return[k,fi(a[f])]})));renderErrors(p,s);p.append(H("Slowest"),tbl("UTC|Tool|Surface|Total#|Verify#|Batch#|Emit#|OK",(u.slowest||[]).map(e=>[fz(e.tsMs),e.tool,e.surface,fm(e.totalUs),fm(e.verifyUs),fi(e.batchSize),fi(e.emittedBytes),bg(e.ok?"yes":"no",e.ok?"g":"r")])));
      if (nextFocus || hadFocus) ((target && $(target)) || $("t3"))?.focus({preventScroll:true});
    },
    rTab=s=>({tools:rTools,models:rModels,sessions:rSess,diagnostics:rDiag})[S.tab](s),sTab=t=>{S.tab=t;Q(".tab-btn").forEach(x=>{const o=x.dataset.tab===t;x.classList.toggle("on",o);sa(x,"aria-selected",o+"")});["tools","models","sessions","diagnostics"].forEach((n,i)=>$("p"+i).hidden=n!==t);if(S.snap)rTab(S.snap)},ren=s=>{S.snap=s;$("btn-export-json").disabled=0;const t=s.transcripts.totals||{},u=s.telemetry.summary||{},m=s.savings.measuredDirect||{},d=s.savings.modeledTurnElimination||{},av=s.availableFilters||{};showWindow(s.window);const cf=d.confidence||"unavailable",cfl=cf[0].toUpperCase()+cf.slice(1),tg=s.timings||{},pr=s.scanProgress||{},wl=(s.window&&s.window.label)||"Window";for(const[k,v]of Object.entries({wb:wl,wb2:wl,kt:fc(t.totalTokens),kts:`${fi(t.sessions)} sess · ${fi(t.llmTurns)} turns`,kh:Math.round(N(t.cacheHitRate)*100)+"%",khs:`${fc(t.cacheReadTokens)} hit · ${fc(t.inputTokens)} in`,km:fi(m.tokensSaved),kmm:`${fi(u.calls)} calls · ${fx(m.compressionRatio)} · ${fi(m.roundTripsSaved)} RT · ${f1(m.concurrencySavedMs)}ms`,kmf:"Measured: "+(m.formula||""),koc:cfl,ko:`${fc(d.uncachedInputTokensFloor)} – ${fc(d.totalContextTokensCeiling)}`,kom:`${fi(d.avoidedTurnsEstimate)} avoided · ${f2(d.withTurnsPer10Ops)} vs ${f2(d.withoutTurnsPer10Ops)}/10`,kof:"Modeled: "+(d.formula||""),kan:s.savings.accountingNote||"",ftm:`t ${f1(tg.telemetryMs)} w ${f1(tg.walkMs)} p ${f1(tg.parseMs)} a ${f1(tg.aggregateMs)}ms · ${fi(pr.filesCached)}c/${fi(pr.filesParsed)}p`}))T(k,v);ps("fm",av.models,S.f.model,"All models");ps("fs",av.hostSurfaces,S.f.hostSurface,"All");ps("ft",av.tools,S.f.tool,"All tools");syncDd();rBreak(t);S.cMap=rUsage(s);rCal((S.win||S.defaultWin)==="all"||S.off?s:S.cal||s,S.cMap);rTab(s);pg(s.scanProgress,s.transcriptStatus);const cn=s.conservation||{},cb=$("fc"),te=N(s.telemetry.telemetryReadErrors),sk=N(s.transcripts.skippedFilesCount),p2=[];if(te>0)p2.push(fi(te)+" err");if(sk>0)p2.push(fi(sk)+" skip");cb.className="pl mn "+(!cn.ok?"r":p2.length?"a":"g");cb.textContent=(cn.ok?`Conservation: 0 drift (${fi((cn.checks||[]).length)})`:`Drift: ${fi(cn.driftCount)}`)+(p2.length?` · Partial (${p2.join(",")})`:"");updateDot(s);T("host",S.off?"Offline":location.host||"127.0.0.1");st(S.off?"offline":s.transcriptStatus==="scanning"?"scanning":"live",S.off?"Offline export":s.transcriptStatus==="scanning"?"Scanning":"Live · SSE")},
    getSnap=async(q,signal)=>{
      const r=await fetch("/api/snapshot"+(q?"?"+q:""),{cache:"no-store",signal});
      if(!r.ok)throw new Error("HTTP "+r.status);
      return r.json();
    },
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
        if(current()){er("");ren(s);syncCal()}
      }catch(e){
        if(current()){er(e.message||e+"");st("error","Disconnected")}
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
    con=()=>{
      if(typeof EventSource==="undefined")return;
      if(S.es)S.es.close();
      const q=qs(),es=S.es=new EventSource("/api/events"+(q?"?"+q:""));
      on(es,"progress",e=>{if(S.es!==es)return;try{const p=JSON.parse(e.data);pg(p,p.done?"ready":"scanning");if(!p.done)st("scanning","Scanning")}catch{}});
      // The server sends this for each connection too. So a reconnect also refreshes the page when a
      // new server process reports the same version numbers as the old one.
      // Older servers send full snapshots instead. Treat both events as a change notification.
      for(const event of ["versions","snapshot"])on(es,event,()=>{if(S.es===es)feed.mark()});
      es.onopen=()=>{
        if(S.es!==es)return;
        feed.wake();
        if(S.snap){er("");const sc=S.snap.transcriptStatus==="scanning";st(sc?"scanning":"live",sc?"Scanning":"Live")}
      };
      es.onerror=()=>{if(S.es===es)st("error","Reconnecting…")};
    },
    go=()=>{
      if(S.off)return;
      if(S.calKey&&S.calKey!==calKey())clearCal();
      S.snap=null;$("btn-export-json").disabled=1;for(const[id,k]of FS)$(id).value=S.f[k]||"";$("wsel").value=S.win||S.defaultWin;syncDd();feed.start();con();
    },bind=()=>{
      bindSidebar();
      if (!$("agy-fast-snapshot")) {
        const saved = Number(LS(errorKey));
        if (Number.isSafeInteger(saved) && saved > 0 && saved <= Date.now()) errorView.through = saved;
      }
      on(D,"visibilitychange",()=>{feed.wake();calFeed.wake()});
      on($("wsel"),"change",e=>{S.win=e.target.value;go()});for(const[id,k]of FS)on($(id),"change",e=>{S.f[k]=e.target.value||"";go()});Q(".mb").forEach(b=>on(b,"click",()=>{S.mode=b.dataset.m;Q(".mb").forEach(x=>x.classList.toggle("on",x===b));if(S.snap)rUsage(S.snap)}));on($("btn-reset"),"click",()=>{S.win="7d";S.f={};S.q="";$("ss").value="";go()});on($("btn-theme"),"click",()=>{const n=isDk()?"light":"dark";sa(D.documentElement,"data-theme",n);LS("agy_fast_theme",n);synT()});on($("btn-export-json"),"click",()=>{if(!S.snap)return;const u=URL.createObjectURL(new Blob([JSON.stringify(S.snap,null,2)],{type:"application/json"})),a=el("a");a.href=u;a.download="agy-fast.json";A(D.body,a);a.click();a.remove();URL.revokeObjectURL(u)});on($("ss"),"input",e=>{S.q=e.target.value||"";if(S.snap)rSess(S.snap)});Q(".tab-btn").forEach(b=>on(b,"click",()=>sTab(b.dataset.tab||"tools")));Q("[data-ic]").forEach(e=>{const g=sv("svg",{viewBox:"0 0 24 24"});A(g,sv("path",{d:IC[+e.dataset.ic]||IC[0]}));A(e,g)});Q(".nb").forEach(b=>on(b,"click",()=>{const k=b.dataset.nav||"ov";Q(".nb").forEach(x=>x.classList.toggle("on",x===b));T("cv",b.textContent.trim());if("ov us cn hb".split(" ").includes(k))$(k).scrollIntoView({behavior:"smooth",block:"start"});else{sTab(k);$("ip").scrollIntoView({behavior:"smooth",block:"start"})}}));Q("select.sel").forEach(mkDd);on(D,"click",e=>{if(!e.target.closest||!e.target.closest(".dd"))clsDd()})},boot=()=>{const st0=LS("agy_fast_theme");if(st0==="dark"||st0==="light")sa(D.documentElement,"data-theme",st0);synT();bind();const e=$("agy-fast-snapshot");if(e){S.off=1;try{const s=JSON.parse(e.textContent);const g0=q1(D,".bm svg");if(g0){const c0=g0.cloneNode(1),lk=el("link");sa(c0,"xmlns",NS);lk.rel="icon";lk.type="image/svg+xml";lk.href="data:image/svg+xml,"+encodeURIComponent(new XMLSerializer().serializeToString(c0));A(D.head,lk)}if(s.filters){for(const[,k]of FS)S.f[k]=s.filters[k]||"";$("fk").value=S.f.sessionKind;$("fts").value=S.f.telemetrySurface}Q("#wsel,.controls select,#btn-reset").forEach(x=>{x.disabled=1;x.title="Offline snapshot"});ren(s)}catch(x){er("Bad snapshot: "+(x.message||x))}return}$("btn-export-json").disabled=1;feed.start();con()};D.readyState==="loading"?on(D,"DOMContentLoaded",boot):boot()})();