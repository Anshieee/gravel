(function(){try{
var root=document.documentElement;var c=document.cookie;
function pref(n){var m=c.match(new RegExp("(?:^|; )"+n+"=([^;]*)"));if(!m)return null;try{return decodeURIComponent(m[1].replace(/\+/g," "));}catch(e){return m[1];}}
function num(n,min,max){var v=parseInt(pref(n),10);return v>=min&&v<=max?v:null;}
var w=pref("workbench_chat_width");var widths={compact:"38rem",comfortable:"46rem",wide:"64rem"};
if(w==="full"){root.style.removeProperty("--chat-content-max-width");}
else if(w&&widths[w]){root.style.setProperty("--chat-content-max-width",widths[w]);}
var g=parseInt(pref("workbench_glass_opacity"),10);
if(g>=40&&g<=100)root.style.setProperty("--glass-opacity",g+"%");
var ct=parseInt(pref("workbench_appearance_contrast"),10);
if(ct>=50&&ct<=200){root.style.setProperty("--appearance-contrast-base",Math.min(ct,100)+"%");root.style.setProperty("--appearance-contrast-boost",Math.max(ct-100,0)+"%");root.style.setProperty("--appearance-contrast-border-boost",(Math.max(ct-100,0)/4)+"%");}
var hw=pref("workbench_html_preview_width");
if(hw==="wide")root.style.setProperty("--html-preview-max-width","64rem");
else if(hw==="full")root.style.setProperty("--html-preview-max-width","none");
else if(hw==="chat")root.style.setProperty("--html-preview-max-width","var(--chat-content-max-width)");
function attr(key,cookie){var v=pref(cookie);if(v!==null)root.dataset[key]=v;}
attr("effortDisplay","workbench_effort_display");attr("mathRendering","workbench_math_rendering");attr("composerContext","workbench_composer_context");attr("envIdentification","workbench_env_identification");attr("fontSmoothing","workbench_font_smoothing");
var pa=num("workbench_panel_animation_ms",0,400);
if(pa!==null)root.style.setProperty("--panel-animation-duration",pa+"ms");
var fs=num("workbench_font_size_interface",12,20);if(fs!==null)root.style.fontSize=fs+"px";
var fp=num("workbench_font_size_prompt",12,20);if(fp!==null)root.style.setProperty("--font-size-prompt",fp+"px");
var fc=num("workbench_font_size_code",10,18);if(fc!==null){root.style.setProperty("--font-size-code",fc+"px");root.style.setProperty("--diffs-font-size",fc+"px");}
var ft=num("workbench_font_size_terminal",8,20);if(ft!==null)root.style.setProperty("--font-size-terminal",ft+"px");
function families(raw){if(!raw)return null;var parts=raw.split(",").map(function(s){s=s.trim();if(!s)return "";if(/^(['"]).*\1$/.test(s))return s;if(/^[a-zA-Z][a-zA-Z0-9-]*$/.test(s))return s;return '"'+s.replace(/"/g,"")+'"';}).filter(Boolean);return parts.length?parts.join(", "):null;}
function stack(cookie,fallback){var f=families(pref(cookie));return f===null?null:f+", "+fallback;}
var sans=stack("workbench_font_family_sans",'-apple-system, BlinkMacSystemFont, "Inter Variable", "Segoe UI", system-ui, sans-serif');
if(sans)root.style.setProperty("--font-sans",sans);
var codeS=stack("workbench_font_family_code",'ui-monospace, "SF Mono", "SFMono-Regular", Menlo, Consolas, "Liberation Mono", monospace');
if(codeS)root.style.setProperty("--font-mono",codeS);
var comp=stack("workbench_font_family_composer","var(--font-sans)");
if(comp)root.style.setProperty("--font-composer",comp);
var term=stack("workbench_font_family_terminal","var(--font-mono)");
if(term)root.style.setProperty("--font-family-terminal",term);
if(pref("workbench_font_smoothing")!=="0")root.style.setProperty("-webkit-font-smoothing","antialiased");
var halves={};var hv=pref("workbench_theme_halves");if(hv){hv.split(",").forEach(function(p){var kv=p.split(":");if(kv.length===2)halves[kv[0].trim()]=kv[1].trim();});}
var modeAttr=root.getAttribute("data-appearance-mode");var tmode=modeAttr==="dark"?"dark":modeAttr==="light"?"light":(window.matchMedia&&window.matchMedia("(prefers-color-scheme: dark)").matches?"dark":"light");
var tid=halves[tmode];
var BUILT_THEMES={"t3-chat":{light:{canvas:"oklch(0.982446 0.010114 325.653)",foreground:"oklch(0.325698 0.116116 325.037)",accent:"oklch(0.591646 0.217985 0.584)",sidebar:"oklch(0.982446 0.010114 325.653)"},dark:{canvas:"oklch(0.22813 0.020366 307.469)",foreground:"oklch(0.980735 0.004092 301.426)",accent:"oklch(0.460685 0.185347 4.099)",sidebar:"oklch(0.22813 0.020366 307.469)"}},"grove":{light:{canvas:"oklch(0.972369 0.005497 157.15)",foreground:"oklch(0.222003 0.03479 328.979)",accent:"oklch(0.523295 0.112292 158.089)",sidebar:"oklch(0.972369 0.005497 157.15)"},dark:{canvas:"oklch(0.260865 0.02152 162.75)",foreground:"oklch(0.990339 0.008411 325.64)",accent:"oklch(0.796228 0.133058 157.319)",sidebar:"oklch(0.260865 0.02152 162.75)"}},"ocean":{light:{canvas:"oklch(0.974199 0.002856 241.597)",foreground:"oklch(0.222003 0.03479 328.979)",accent:"oklch(0.536684 0.120219 247.01)",sidebar:"oklch(0.974199 0.002856 241.597)"},dark:{canvas:"oklch(0.242641 0.024125 250.573)",foreground:"oklch(0.990339 0.008411 325.64)",accent:"oklch(0.758933 0.105833 241.548)",sidebar:"oklch(0.242641 0.024125 250.573)"}},"ember":{light:{canvas:"oklch(0.976527 0.002685 60.725)",foreground:"oklch(0.222003 0.03479 328.979)",accent:"oklch(0.552831 0.129438 44.656)",sidebar:"oklch(0.976527 0.002685 60.725)"},dark:{canvas:"oklch(0.245899 0.019144 42.044)",foreground:"oklch(0.990339 0.008411 325.64)",accent:"oklch(0.762174 0.124117 52.082)",sidebar:"oklch(0.245899 0.019144 42.044)"}},"iris":{light:{canvas:"oklch(0.976531 0.003855 303.226)",foreground:"oklch(0.222003 0.03479 328.979)",accent:"oklch(0.525348 0.15373 294.176)",sidebar:"oklch(0.976531 0.003855 303.226)"},dark:{canvas:"oklch(0.225975 0.031062 293.741)",foreground:"oklch(0.990339 0.008411 325.64)",accent:"oklch(0.671712 0.169136 293.929)",sidebar:"oklch(0.225975 0.031062 293.741)"}}};
function tmix(a,pct,b){return "color-mix(in oklab, "+a+" "+pct+"%, "+b+")";}
function applyTheme(p){var fg=p.foreground||(tmode==="dark"?"#f5f5f5":"#18181b");var act=p.messageAction||p.accent;var base=p.border||tmix(fg,14,p.canvas);var bord="color-mix(in srgb, "+base+" var(--appearance-contrast-base, 100%), "+fg+" var(--appearance-contrast-border-boost, 0%))";function sv(k,v){if(v)root.style.setProperty(k,v);}sv("--background",p.canvas);sv("--foreground",fg);sv("--sidebar",p.sidebar||p.canvas);sv("--sidebar-foreground",fg);sv("--card",p.surface||tmix(p.canvas,94,fg));sv("--popover",p.surface||tmix(p.canvas,94,fg));sv("--card-foreground",fg);sv("--secondary",tmix(p.canvas,96,fg));sv("--muted",tmix(p.canvas,96,fg));sv("--muted-foreground",tmix(fg,62,p.canvas));sv("--placeholder",tmix(fg,62,p.canvas));sv("--icon-muted",tmix(fg,62,p.canvas));sv("--accent",p.accentSurface||tmix(p.accent,18,p.canvas));sv("--accent-foreground",fg);sv("--primary",act);sv("--ring",act);sv("--accent-color",act);sv("--border",bord);sv("--input",bord);sv("--sidebar-border",bord);sv("--sidebar-control-surface",tmix(p.canvas,96,fg));sv("--message-surface",p.messageSurface||tmix(p.accent,16,p.canvas));sv("--code-background",p.codeBackground||tmix(p.canvas,96,fg));sv("--code-foreground",fg);}
if(tid&&tid!=="default"){var tpal=null;var tcss="";if(BUILT_THEMES[tid]){tpal=BUILT_THEMES[tid][tmode];}else{try{var customs=JSON.parse(pref("workbench_custom_themes")||"[]");for(var ci=0;ci<customs.length;ci++){var ct=customs[ci];if(ct&&ct.id===tid){if(ct.appearance===tmode)tpal=ct.colors;else if(ct.variants&&ct.variants[tmode])tpal=ct.variants[tmode].colors||ct.variants[tmode];tcss=ct.css||"";break;}}}catch(e){}}if(tpal){applyTheme(tpal);if(tcss){var tstyle=document.createElement("style");tstyle.id="workbench-custom-theme-css";tstyle.textContent=tcss;root.appendChild(tstyle);}}}
}catch(e){}})();
