(function(){
var main=document.getElementById('main');if(!main)return;
function keep(){var o={};main.querySelectorAll('details[data-key]').forEach(function(d){o[d.dataset.key]=d.open});return o}
function put(o){main.querySelectorAll('details[data-key]').forEach(function(d){if(d.dataset.key in o)d.open=o[d.dataset.key]})}
var busy=false;
function refresh(){
if(busy||document.visibilityState!=='visible')return;busy=true;
fetch(location.href,{headers:{'X-Board-Partial':'1'},credentials:'same-origin',cache:'no-store'})
.then(function(r){if(r.status===401){location.reload();return null}
var t=r.headers.get('X-Board-Time');var s=document.getElementById('stamp');if(t&&s)s.textContent=t;
return r.ok?r.text():null})
.then(function(html){if(html!==null&&html!==undefined){var o=keep();main.innerHTML=html;put(o)}})
.catch(function(){}).then(function(){busy=false})}
setInterval(refresh,30000);
document.addEventListener('visibilitychange',function(){if(document.visibilityState==='visible')refresh()});
})();
