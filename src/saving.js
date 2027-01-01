// Says what there is in the page, as the parts of one file: texts, and the addresses and style sheets
// in between that `saving.rs` in `servo-script` loads. It runs in the page like its own scripts, so it
// must not get anything that they couldn't have. Returns null for what isn't such a page.

const root = document.documentElement;
if (!/html/.test(document.contentType) || root.querySelector(":scope > rustybrowser-reading")) {
    return null;
}

const DROPPED = ["base", "noscript", "script", "template"];
const ADDRESSES = ["action", "formaction", "href", "src", "xlink:href"];
const mark = `part${Math.random().toString(36).slice(2)}x`;
const parts = [];
const part = it => `${mark}${parts.push(it) - 1}:`;
// Nothing in it loads or runs.
const other = document.implementation.createHTMLDocument("");

const absolute = (address, node) => {
    try {
        return new URL(address, node.baseURI).href;
    } catch {
        return "";
    }
};
const image = (address, node) => {
    const url = absolute(address, node);
    return url.startsWith("data:") ? url : url && part({ image: url });
};
const rulesOf = sheet => [...sheet.cssRules].map(rule => rule.cssText).join("\n");
const style = (content, media) => {
    const made = other.createElement("style");
    if (media) made.setAttribute("media", media);
    made.textContent = part(content);
    return made;
};
const sheet = (text, base, in_attribute = false) => ({ sheet: { text, base }, in_attribute });
const addStyles = (from, to) => {
    for (const each of from.adoptedStyleSheets ?? []) {
        if (!each.disabled) to.append(style(sheet(rulesOf(each), document.baseURI), each.media.mediaText));
    }
};

const copyLink = node => {
    if (node.relList.contains("icon")) {
        const made = other.importNode(node, false);
        made.setAttribute("href", image(node.href, node));
        return made;
    }
    const isShown = node.relList.contains("stylesheet") && !node.relList.contains("alternate");
    if (!isShown || !node.href || node.disabled || node.sheet?.disabled) return null;
    return style({ link: node.href }, node.media);
};

const copyStyle = node => {
    if (node.sheet?.disabled) return null;
    // Some scripts only add rules, which aren't in the text.
    const isEmpty = !node.textContent.trim();
    const text = isEmpty && node.sheet ? rulesOf(node.sheet) : node.textContent;
    return style(sheet(text, node.baseURI), node.media);
};

// The address that the browser chose for an image, and how dense its pixels are.
const fixImage = (node, made) => {
    const address = node.currentSrc || node.src;
    if (!address) return;
    const around = node.parentNode?.localName === "picture" ? node.parentNode.querySelectorAll("source") : [];
    const choices = [...around, node].map(it => it.getAttribute("srcset") ?? "").join(", ");
    const chosen = [...choices.matchAll(/(\S*[^\s,])\s+([\d.]+)([xw])/g)]
        .find(([, choice]) => absolute(choice, node) === address);
    const density = chosen ? chosen[2] / (chosen[3] === "x" ? 1 : node.naturalWidth) : 1;
    if (density === 1 || !Number.isFinite(density)) {
        made.setAttribute("src", image(address, node));
    } else {
        made.removeAttribute("src");
        made.setAttribute("srcset", `${image(address, node)} ${density}x`);
    }
};

// What was drawn lies behind an empty canvas then, so that the same styles fit.
const fixCanvas = (node, made) => {
    try {
        const style = made.getAttribute("style") ?? "";
        const picture = `url("${node.toDataURL()}") 0 0 / 100% 100% no-repeat content-box`;
        made.setAttribute("style", `${style}; background: ${picture}`);
    } catch {
        // It shows something of another site.
    }
};

const copy = node => {
    if (node.nodeType === Node.TEXT_NODE) return other.createTextNode(node.data);
    if (node.nodeType !== Node.ELEMENT_NODE) return null;
    const name = node.localName;
    if (DROPPED.includes(name)) return null;
    if (name === "link") return copyLink(node);
    if (name === "style") return copyStyle(node);
    if (name === "source" && node.parentNode.localName === "picture") return null;
    if (name === "meta" && (node.hasAttribute("charset") || node.hasAttribute("http-equiv"))) return null;

    const made = other.importNode(node, false);
    for (const attribute of ["nonce", "sizes", "srcset"]) made.removeAttribute(attribute);
    for (const attribute of ADDRESSES) {
        const address = made.getAttribute(attribute);
        if (address && !address.startsWith("#")) {
            made.setAttribute(attribute, absolute(address, node) || address);
        }
    }
    const styles = made.getAttribute("style");
    if (styles && /url\(|image-set\(/i.test(styles)) {
        made.setAttribute("style", part(sheet(styles, node.baseURI, true)));
    }
    for (const attribute of ["background", "poster"]) {
        if (made.hasAttribute(attribute)) {
            made.setAttribute(attribute, image(made.getAttribute(attribute), node));
        }
    }
    if (name === "object" && node.data) made.setAttribute("data", node.data);
    if (name === "img") fixImage(node, made);
    if (name === "input" && node.type === "image") made.setAttribute("src", image(node.src, node));
    if (name === "input" && node.type === "password") made.removeAttribute("value");
    if (name === "image") {
        for (const attribute of ["href", "xlink:href"]) {
            if (made.hasAttribute(attribute)) {
                made.setAttribute(attribute, image(made.getAttribute(attribute), node));
            }
        }
    }
    if (name === "canvas") fixCanvas(node, made);
    if (node.shadowRoot) {
        const inside = other.createElement("template");
        inside.setAttribute("shadowrootmode", "open");
        fill(node.shadowRoot, inside.content);
        made.append(inside);
    }
    fill(node, made);
    return made;
};

const fill = (from, to) => {
    for (const child of from.childNodes) {
        const made = copy(child);
        if (made) to.append(made);
    }
    addStyles(from, to);
};

const made = copy(root);
const head = made.querySelector("head") ?? made;
addStyles(document, head);
const charset = other.createElement("meta");
charset.setAttribute("charset", "utf-8");
// Scripts would load the page again, or change what was saved.
const rules = other.createElement("meta");
rules.setAttribute("http-equiv", "Content-Security-Policy");
rules.setAttribute("content", "script-src 'none'");
head.prepend(charset, rules);

const type = document.doctype;
// The others only matter for which mode the page is shown in.
const publicId = type?.publicId && ` PUBLIC "${type.publicId}" "${type.systemId}"`;
const start = type ? `<!DOCTYPE ${type.name}${publicId}>\n` : "";
const pieces = (start + made.outerHTML).split(new RegExp(`${mark}(\\d+):`));
return JSON.stringify(pieces.map((piece, index) => (index % 2 ? parts[piece] : piece)));
