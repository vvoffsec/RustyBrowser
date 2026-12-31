// Shows only the article of a page, or the whole page again. It runs in the page like its own
// scripts, right after Readability. Returns whether there is something to show.

const NAME = "rustybrowser-reading";
const root = document.documentElement;
const last = root.querySelector(`:scope > ${NAME}`);
if (last) {
    last.dispatchEvent(new Event("leave"));
    return true;
}

const isDark = matchMedia("(prefers-color-scheme: dark)").matches;
const [paper, ink, quiet, line, link] = isDark
    ? ["#151718", "#dfe3e4", "#9fa7ab", "#2f3437", "#f3946a"]
    : ["#f6f7f7", "#16191b", "#596064", "#dadedf", "#a23d14"];
const HEADING = "font-weight: 600; line-height: 1.3; margin: 1.6em 0 0.6em; font-size: ";
const BLOCK = "margin: 0 0 1.2em; ";
const CELL = `border: 1px solid ${line}; padding: 6px 10px; text-align: start; vertical-align: top`;
// All that an article can have. A page can forbid style sheets, but not these.
const STYLES = {
    a: `color: ${link}; text-decoration: underline`,
    b: "font-weight: 600",
    blockquote: `${BLOCK}border-inline-start: 3px solid ${line}; padding-inline-start: 18px; color: ${quiet}`,
    br: "",
    code: "font-family: monospace; font-size: 0.9em",
    dd: "margin-inline-start: 1.5em",
    div: "",
    dl: BLOCK,
    dt: "font-weight: 600",
    em: "",
    figcaption: `font-size: 15px; color: ${quiet}`,
    figure: "margin: 1.6em 0",
    h1: `${HEADING}28px`,
    h2: `${HEADING}25px`,
    h3: `${HEADING}22px`,
    h4: `${HEADING}19px`,
    h5: `${HEADING}19px`,
    h6: `${HEADING}19px`,
    hr: `border: 0; border-top: 1px solid ${line}; margin: 2em 0`,
    i: "",
    img: "max-width: 100%; height: auto",
    li: "margin: 0 0 0.4em",
    mark: "",
    ol: `${BLOCK}padding-inline-start: 1.6em`,
    p: BLOCK,
    pre: `${BLOCK}font-family: monospace; font-size: 15px; white-space: pre-wrap; overflow-wrap: anywhere`,
    s: "",
    section: "",
    small: "",
    span: "",
    strong: "font-weight: 600",
    sub: "",
    sup: "",
    table: `${BLOCK}border-collapse: collapse; font-size: 16px`,
    tbody: "",
    td: CELL,
    tfoot: "",
    th: `${CELL}; font-weight: 600`,
    thead: "",
    tr: "",
    u: "",
    ul: `${BLOCK}padding-inline-start: 1.6em`,
};
// What is in any other element still counts, but not in these.
const GONE = "button,iframe,input,math,noscript,object,script,select,style,svg,template,textarea,title";
const KEPT = { img: ["alt", "height", "width"], li: ["value"], ol: ["start"], td: ["colspan", "rowspan"] };
KEPT.th = KEPT.td;

/** An address of the web, or a picture that is written in the page, or nothing. */
const address = (text, isPicture) => {
    const url = text && URL.canParse(text, document.baseURI) ? new URL(text, document.baseURI) : null;
    const allowed = isPicture ? /^(https?:|blob:|data:image\/)/ : /^(https?|mailto|tel):/;
    return url && allowed.test(url.href) ? url.href : null;
};

/** What Readability gives back can come from markup that did nothing before. So it's made anew. */
const copy = (from, to) => {
    for (const node of from.childNodes) {
        if (node.nodeType === Node.TEXT_NODE) {
            to.append(node.data);
        }
        if (node.nodeType !== Node.ELEMENT_NODE || node.matches(GONE)) {
            continue;
        }
        const name = node.localName;
        if (!Object.hasOwn(STYLES, name)) {
            copy(node, to);
            continue;
        }
        const made = make(name, STYLES[name], to);
        for (const kept of ["dir", "id", "lang", ...(KEPT[name] ?? [])]) {
            if (node.hasAttribute(kept)) {
                made.setAttribute(kept, node.getAttribute(kept));
            }
        }
        const target = address(node.getAttribute(name === "img" ? "src" : "href"), name === "img");
        if (name === "a" && target) {
            made.href = target;
        } else if (name === "img") {
            if (!target) {
                made.remove();
                continue;
            }
            made.src = target;
        }
        copy(node, made);
    }
};

const make = (name, style, parent, text = "") => {
    const made = document.createElement(name);
    made.style.cssText = style;
    made.append(text);
    parent.append(made);
    return made;
};

const article = /html/.test(document.contentType)
    && new Readability(document.cloneNode(true), { serializer: it => it }).parse();
if (!article || article.length < 200) {
    return false;
}

// The title often ends with the name of the website.
const headings = [...document.querySelectorAll("h1")].map(it => it.textContent.trim());
const title = headings.find(it => it && article.title.startsWith(it)) ?? article.title;

const host = document.createElement(NAME);
host.style.cssText = "all: initial; display: block";
const inside = host.attachShadow({ mode: "closed" });
const sheet = make("div", `box-sizing: border-box; min-height: 100vh; padding: 48px 24px 96px;
    background: ${paper}; color: ${ink}; font: 19px/1.65 sans-serif; overflow-wrap: break-word`, inside);
const column = make("div", "max-width: 680px; margin: 0 auto", sheet);
column.dir = article.dir || "auto";
column.lang = article.lang ?? "";
const leave = make("button", `all: unset; cursor: pointer; font-size: 15px; color: ${link};
    text-decoration: underline`, column, "Leave reading mode");
make("h1", "font-weight: 600; font-size: 34px; line-height: 1.25; margin: 24px 0 12px", column, title);
const minutes = Math.max(1, Math.round(article.textContent.trim().split(/\s+/).length / 230));
const about = [article.byline, article.siteName, `${minutes} min`].filter(Boolean).join(" · ");
make("div", `font-size: 15px; color: ${quiet}; padding-bottom: 20px; margin-bottom: 28px;
    border-bottom: 1px solid ${line}`, column, about);
copy(article.content, make("div", "", column));

const before = [root.style.cssText, document.body.style.cssText, scrollX, scrollY];
leave.addEventListener("click", () => host.dispatchEvent(new Event("leave")));
host.addEventListener("leave", () => {
    host.remove();
    [root.style.cssText, document.body.style.cssText] = before;
    scrollTo(before[2], before[3]);
}, { once: true });
// A link to another part of the article.
column.addEventListener("click", event => {
    const link = event.target.closest?.("a[href]");
    const [page, part] = link?.href.split("#") ?? [];
    const target = part && page === location.href.split("#")[0] && inside.getElementById(decodeURI(part));
    if (target) {
        event.preventDefault();
        target.scrollIntoView();
    }
});
root.style.cssText = `all: initial !important; display: block !important; overflow: auto !important;
    background: ${paper} !important`;
document.body.style.setProperty("display", "none", "important");
root.append(host);
scrollTo(0, 0);
return true;
