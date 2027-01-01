//! Shared markdown extraction script used by the LP.getMarkdown CDP method
//! and the CLI `--dump markdown` mode. Lives in obscura-js so both
//! obscura-cdp and obscura-cli can call it without depending on each other.

/// JS expression that walks `document.body` and returns a markdown string.
/// Must be evaluated against a Page that has a fully-bootstrapped JS runtime.
pub const HTML_TO_MARKDOWN_JS: &str = r#"
(function() {
    // Source indentation is not content: outside <pre> a run of white space
    // is one space, as it is on the rendered page.
    function text(node) {
        var t = node.textContent || '';
        if (!/[\t\n\f\r]|  /.test(t)) return t;
        var parent = node.parentNode;
        if (parent && parent.closest && parent.closest('pre')) return t;
        return t.replace(/[ \t\n\f\r]+/g, ' ');
    }
    function hidden(el) {
        try { return getComputedStyle(el).display === 'none'; } catch (e) { return false; }
    }
    function tidy(md) {
        return md.split(/(\n```\n[\s\S]*?\n```\n)/).map(function(part, i) {
            if (i % 2) return part;
            return part.replace(/[ \t]+\n/g, '\n').replace(/\n[ \t]+/g, '\n');
        }).join('');
    }
    function toMd(el, depth, children, cells) {
        if (!el) return '';
        if (el.nodeType === 3) return text(el);
        if (el.nodeType !== 1) return '';
        if (depth !== -1 && hidden(el)) return '';
        // Keep ordinary pages on the recursive fast path, with a bounded stack.
        // Computed styles walk the ancestors, so deeper boxes are not checked.
        if (depth === 128) {
            var stack = [{ node: el, kids: el.childNodes || [], index: 0, children: '', cells: [] }];
            while (stack.length) {
                var frame = stack[stack.length - 1];
                if (frame.index < frame.kids.length) {
                    var child = frame.kids[frame.index++];
                    if (child.nodeType === 3) frame.children += text(child);
                    else if (child.nodeType === 1) stack.push({ node: child, kids: child.childNodes || [], index: 0, children: '', cells: [] });
                    continue;
                }
                var out = toMd(frame.node, -1, frame.children, frame.cells);
                stack.pop();
                if (!stack.length) return out;
                var parent = stack[stack.length - 1];
                parent.children += out;
                parent.cells.push(out);
            }
        }
        var tag = (el.tagName || '').toLowerCase();
        if (depth !== -1) {
            children = '';
            cells = tag === 'tr' ? [] : null;
            var cn = el.childNodes || [];
            for (var i = 0; i < cn.length; i++) {
                var converted = toMd(cn[i], depth + 1);
                children += converted;
                if (cells && cn[i].nodeType === 1) cells.push(converted);
            }
        }
        children = children.replace(/\n{3,}/g, '\n\n');
        switch(tag) {
            case 'h1': return '\n# ' + children.trim() + '\n\n';
            case 'h2': return '\n## ' + children.trim() + '\n\n';
            case 'h3': return '\n### ' + children.trim() + '\n\n';
            case 'h4': return '\n#### ' + children.trim() + '\n\n';
            case 'h5': return '\n##### ' + children.trim() + '\n\n';
            case 'h6': return '\n###### ' + children.trim() + '\n\n';
            case 'p': return '\n' + children.trim() + '\n\n';
            case 'br': return '\n';
            case 'hr': return '\n---\n\n';
            case 'strong': case 'b': return '**' + children + '**';
            case 'em': case 'i': return '*' + children + '*';
            case 'code': return '`' + children + '`';
            case 'pre': return '\n```\n' + children + '\n```\n\n';
            case 'blockquote': return '\n> ' + children.trim().replace(/\n/g, '\n> ') + '\n\n';
            case 'a':
                var href = el.getAttribute('href') || '';
                if (href && children.trim()) return '[' + children.trim() + '](' + href + ')';
                return children;
            case 'img':
                var src = el.getAttribute('src') || '';
                var alt = el.getAttribute('alt') || '';
                return '![' + alt + '](' + src + ')';
            case 'ul': case 'ol':
                return '\n' + children + '\n';
            case 'li':
                var listParent = el.parentNode;
                var isOrdered = listParent && listParent.tagName && listParent.tagName.toLowerCase() === 'ol';
                var bullet = isOrdered ? '1. ' : '- ';
                return bullet + children.trim() + '\n';
            case 'table': return '\n' + children + '\n';
            case 'thead': case 'tbody': case 'tfoot': return children;
            case 'tr':
                for (var j = 0; j < cells.length; j++) cells[j] = cells[j].trim();
                return '| ' + cells.join(' | ') + ' |\n';
            case 'th': case 'td': return children;
            case 'script': case 'style': case 'noscript': case 'link': case 'meta': return '';
            case 'div': case 'section': case 'article': case 'main': case 'aside': case 'nav': case 'header': case 'footer':
                return '\n' + children;
            case 'span': return children;
            default: return children;
        }
    }
    var body = document.body || document.documentElement;
    var md = toMd(body, 0);
    md = tidy(md).replace(/\n{3,}/g, '\n\n').trim();
    return md;
})()
"#;
