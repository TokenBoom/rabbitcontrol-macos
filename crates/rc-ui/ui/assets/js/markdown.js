/* markdown.js —— GitHub Release 更新说明安全 Markdown 渲染器（纯 DOM 构建，零 HTML 注入）
 *
 * 安全红线：
 *   - 严禁使用任何 HTML 字符串注入 API；所有节点严格经由
 *     document.createElement / document.createTextNode / document.createDocumentFragment 构建。
 *   - 原始 HTML 标签（如 <script>、<img onerror=...>）一律作为纯文本字面量渲染。
 *   - 链接 [label](url) 严格白名单放行 https: 协议；javascript:/data:/http:/畸形 URL 一律回退为纯文本。
 *   - 词法扫描为线性左到右推进，避免回溯型正则（无 ReDoS 风险）。
 *
 * UMD-lite：
 *   - 浏览器：<script src=".../markdown.js"></script> 挂载 window.RCMarkdown
 *   - Node：require('./markdown.js') 导出同一 API（便于单元测试）
 */

(function (root, factory) {
  "use strict";
  var api = factory();
  if (typeof module === "object" && module.exports) {
    module.exports = api;
  } else {
    root.RCMarkdown = api;
  }
})(
  typeof window !== "undefined"
    ? window
    : typeof globalThis !== "undefined"
      ? globalThis
      : this,
  function () {
  "use strict";

  var ESCAPABLE_ASCII = /^[!"#$%&'()*+,\-./:;<=>?@[\\\]^_`{|}~]$/;
  var ASCII_WORD_CHAR = /^[a-zA-Z0-9_]$/;
  var LANG_TOKEN_RE = /^[a-zA-Z0-9_-]+$/;
  var FENCE_OPEN_RE = /^[ ]{0,3}(`{3,}|~{3,})(.*)$/;
  var HEADING_RE = /^[ ]{0,3}(#{1,6})(?:[ \t]+(.*?))?[ \t]*$/;
  var HR_RE = /^[ ]{0,3}(?:(\*[ \t]*){3,}|(-[ \t]*){3,}|(_[ \t]*){3,})$/;
  var QUOTE_RE = /^[ ]{0,3}>[ ]?(.*)$/;
  var UL_RE = /^([ \t]*)([-*+])[ \t]+(.*)$/;
  var OL_RE = /^([ \t]*)(\d{1,9})\.[ \t]+(.*)$/;
  var HTTPS_FALLBACK_RE =
    /^https:\/\/[a-zA-Z0-9.-]+(?::\d{1,5})?(?:[/?#][^\s\u0000-\u001f\u007f]*)?$/i;

  function isSafeHttpsUrl(rawUrl) {
    if (typeof rawUrl !== "string") return null;
    var trimmed = rawUrl.trim();
    if (!trimmed) return null;
    if (trimmed.charAt(0) === "<" && trimmed.charAt(trimmed.length - 1) === ">") {
      trimmed = trimmed.slice(1, -1).trim();
    }
    if (!trimmed || /[\s\u0000-\u001f\u007f]/.test(trimmed)) return null;
    if (!/^https:\/\//i.test(trimmed)) return null;
    if (typeof URL === "function") {
      try {
        var parsed = new URL(trimmed);
        if (parsed.protocol !== "https:" || !parsed.hostname || parsed.username || parsed.password) {
          return null;
        }
        return parsed.href;
      } catch (_e) {
        return null;
      }
    }
    if (!HTTPS_FALLBACK_RE.test(trimmed)) return null;
    if (trimmed.indexOf("@") !== -1) {
      var hostPart = trimmed.slice(8).split(/[/?#]/)[0];
      if (hostPart.indexOf("@") !== -1) return null;
    }
    return trimmed;
  }

  function measureIndent(ws) {
    var width = 0;
    for (var i = 0; i < ws.length; i += 1) {
      width += ws.charAt(i) === "\t" ? 2 : 1;
    }
    return width;
  }

  function parseListItem(line) {
    var m = UL_RE.exec(line);
    if (m) {
      return {
        ordered: false,
        start: 1,
        indent: measureIndent(m[1]),
        text: m[3]
      };
    }
    m = OL_RE.exec(line);
    if (m) {
      return {
        ordered: true,
        start: parseInt(m[2], 10) || 1,
        indent: measureIndent(m[1]),
        text: m[3]
      };
    }
    return null;
  }

  function parseFenceOpen(line) {
    var m = FENCE_OPEN_RE.exec(line);
    if (!m) return null;
    var marker = m[1];
    var fenceChar = marker.charAt(0);
    var info = m[2] || "";
    if (fenceChar === "`" && info.indexOf("`") !== -1) return null;
    var firstToken = info.trim().split(/\s+/)[0] || "";
    var lang = LANG_TOKEN_RE.test(firstToken) ? firstToken : "";
    return {
      fenceChar: fenceChar,
      fenceLen: marker.length,
      lang: lang
    };
  }

  function isFenceClose(line, fence) {
    var trimmed = line.replace(/^[ ]{0,3}/, "");
    var count = 0;
    while (count < trimmed.length && trimmed.charAt(count) === fence.fenceChar) {
      count += 1;
    }
    if (count < fence.fenceLen) return false;
    return /^[ \t]*$/.test(trimmed.slice(count));
  }

  function parseHeading(line) {
    var m = HEADING_RE.exec(line);
    if (!m) return null;
    var level = m[1].length;
    var raw = m[2] || "";
    var cleaned = raw.replace(/[ \t]+#+[ \t]*$/, "");
    if (/^#+[ \t]*$/.test(cleaned)) cleaned = "";
    return { level: level, text: cleaned };
  }

  function isBlockBoundary(line) {
    if (line.trim() === "") return true;
    if (parseFenceOpen(line)) return true;
    if (parseHeading(line)) return true;
    if (HR_RE.test(line)) return true;
    if (QUOTE_RE.test(line)) return true;
    if (parseListItem(line)) return true;
    return false;
  }

  function countCharRun(text, idx, ch) {
    var end = idx;
    while (end < text.length && text.charAt(end) === ch) {
      end += 1;
    }
    return end - idx;
  }

  function findClosingBackticks(text, startIdx, tickLen) {
    var i = startIdx;
    while (i < text.length) {
      if (text.charAt(i) === "`") {
        var run = countCharRun(text, i, "`");
        if (run === tickLen) return i;
        i += run;
      } else {
        i += 1;
      }
    }
    return -1;
  }

  function findClosingBold(text, startIdx, marker, requireWordBoundary) {
    var i = startIdx;
    var len = text.length;
    var ch = marker.charAt(0);
    while (i < len) {
      var cur = text.charAt(i);
      if (cur === "\\" && i + 1 < len) {
        i += 2;
        continue;
      }
      if (cur === "`") {
        var tickLen = countCharRun(text, i, "`");
        var closeTick = findClosingBackticks(text, i + tickLen, tickLen);
        if (closeTick !== -1) {
          i = closeTick + tickLen;
          continue;
        }
        i += tickLen;
        continue;
      }
      if (cur === ch && text.charAt(i + 1) === ch) {
        var prev = i > 0 ? text.charAt(i - 1) : "";
        var next = i + 2 < len ? text.charAt(i + 2) : "";
        if (prev && !/\s/.test(prev)) {
          if (!requireWordBoundary || (prev !== "_" && (!next || !ASCII_WORD_CHAR.test(next)))) {
            return i;
          }
        }
      }
      i += 1;
    }
    return -1;
  }

  function parseLinkAt(text, startIdx) {
    var len = text.length;
    var i = startIdx + 1;
    var bracketDepth = 1;
    var closeBracket = -1;
    while (i < len) {
      var cur = text.charAt(i);
      if (cur === "\\" && i + 1 < len) {
        i += 2;
        continue;
      }
      if (cur === "`") {
        var tickLen = countCharRun(text, i, "`");
        var closeTick = findClosingBackticks(text, i + tickLen, tickLen);
        i = closeTick !== -1 ? closeTick + tickLen : i + tickLen;
        continue;
      }
      if (cur === "[") {
        bracketDepth += 1;
      } else if (cur === "]") {
        bracketDepth -= 1;
        if (bracketDepth === 0) {
          closeBracket = i;
          break;
        }
      }
      i += 1;
    }
    if (closeBracket === -1 || text.charAt(closeBracket + 1) !== "(") {
      return null;
    }

    var j = closeBracket + 2;
    var parenDepth = 1;
    var closeParen = -1;
    while (j < len) {
      var c = text.charAt(j);
      if (c === "\\" && j + 1 < len) {
        j += 2;
        continue;
      }
      if (c === "(") {
        parenDepth += 1;
      } else if (c === ")") {
        parenDepth -= 1;
        if (parenDepth === 0) {
          closeParen = j;
          break;
        }
      }
      j += 1;
    }
    if (closeParen === -1) return null;

    var rawInside = text.slice(closeBracket + 2, closeParen).trim();
    var urlPart = rawInside;
    if (urlPart.charAt(0) === "<") {
      var gt = urlPart.indexOf(">");
      if (gt > 0) urlPart = urlPart.slice(1, gt);
    } else {
      var titleMatch = /^(\S+)[ \t]+(?:"[^"]*"|'[^']*')$/.exec(urlPart);
      if (titleMatch) urlPart = titleMatch[1];
    }

    return {
      label: text.slice(startIdx + 1, closeBracket),
      safeHref: isSafeHttpsUrl(urlPart),
      endIdx: closeParen + 1
    };
  }

  function appendInline(parent, text, doc, inLink) {
    var len = text.length;
    var pos = 0;
    var buf = "";

    function flushBuf() {
      if (buf.length > 0) {
        parent.appendChild(doc.createTextNode(buf));
        buf = "";
      }
    }

    while (pos < len) {
      var ch = text.charAt(pos);

      if (ch === "\\" && pos + 1 < len && ESCAPABLE_ASCII.test(text.charAt(pos + 1))) {
        buf += text.charAt(pos + 1);
        pos += 2;
        continue;
      }

      if (ch === "`") {
        var tickLen = countCharRun(text, pos, "`");
        var closeTick = findClosingBackticks(text, pos + tickLen, tickLen);
        if (closeTick !== -1) {
          flushBuf();
          var rawCode = text.slice(pos + tickLen, closeTick);
          if (
            rawCode.length >= 2 &&
            rawCode.charAt(0) === " " &&
            rawCode.charAt(rawCode.length - 1) === " " &&
            /[^ ]/.test(rawCode)
          ) {
            rawCode = rawCode.slice(1, -1);
          }
          var codeEl = doc.createElement("code");
          codeEl.className = "rc-md__inline-code";
          codeEl.appendChild(doc.createTextNode(rawCode));
          parent.appendChild(codeEl);
          pos = closeTick + tickLen;
          continue;
        }
        buf += text.slice(pos, pos + tickLen);
        pos += tickLen;
        continue;
      }

      if (ch === "[" && !inLink) {
        var link = parseLinkAt(text, pos);
        if (link) {
          if (link.safeHref) {
            flushBuf();
            var anchor = doc.createElement("a");
            anchor.className = "rc-md__link";
            anchor.setAttribute("href", link.safeHref);
            anchor.setAttribute("target", "_blank");
            anchor.setAttribute("rel", "noopener noreferrer");
            appendInline(anchor, link.label, doc, true);
            parent.appendChild(anchor);
          } else {
            buf += text.slice(pos, link.endIdx);
          }
          pos = link.endIdx;
          continue;
        }
      }

      if (ch === "*" && text.charAt(pos + 1) === "*") {
        var nextStarChar = text.charAt(pos + 2);
        if (nextStarChar && !/\s/.test(nextStarChar)) {
          var closeStar = findClosingBold(text, pos + 2, "**", false);
          if (closeStar > pos + 2) {
            flushBuf();
            var strongStar = doc.createElement("strong");
            strongStar.className = "rc-md__strong";
            appendInline(strongStar, text.slice(pos + 2, closeStar), doc, inLink);
            parent.appendChild(strongStar);
            pos = closeStar + 2;
            continue;
          }
        }
      }

      if (ch === "_" && text.charAt(pos + 1) === "_") {
        var prevChar = pos > 0 ? text.charAt(pos - 1) : "";
        var nextUnderChar = text.charAt(pos + 2);
        if (
          (!prevChar || !ASCII_WORD_CHAR.test(prevChar)) &&
          nextUnderChar &&
          !/\s|_/.test(nextUnderChar)
        ) {
          var closeUnder = findClosingBold(text, pos + 2, "__", true);
          if (closeUnder > pos + 2) {
            flushBuf();
            var strongUnder = doc.createElement("strong");
            strongUnder.className = "rc-md__strong";
            appendInline(strongUnder, text.slice(pos + 2, closeUnder), doc, inLink);
            parent.appendChild(strongUnder);
            pos = closeUnder + 2;
            continue;
          }
        }
      }

      buf += ch;
      pos += 1;
    }

    flushBuf();
  }

  function stripTrailingHardBreak(line) {
    if (/[ ]{2,}$/.test(line)) {
      return line.replace(/[ ]{2,}$/, "");
    }
    var bsCount = 0;
    for (var k = line.length - 1; k >= 0 && line.charAt(k) === "\\"; k -= 1) {
      bsCount += 1;
    }
    if (bsCount % 2 === 1) {
      return line.slice(0, -1);
    }
    return line;
  }

  function appendParagraphLines(parent, lines, doc) {
    for (var i = 0; i < lines.length; i += 1) {
      if (i > 0) {
        parent.appendChild(doc.createElement("br"));
      }
      var cleanLine = i < lines.length - 1 ? stripTrailingHardBreak(lines[i]) : lines[i];
      appendInline(parent, cleanLine, doc, false);
    }
  }

  function renderBlocks(lines, container, doc) {
    var i = 0;
    var len = lines.length;

    while (i < len) {
      var line = lines[i];

      if (line.trim() === "") {
        i += 1;
        continue;
      }

      var fence = parseFenceOpen(line);
      if (fence) {
        i += 1;
        var codeLines = [];
        while (i < len && !isFenceClose(lines[i], fence)) {
          codeLines.push(lines[i]);
          i += 1;
        }
        if (i < len && isFenceClose(lines[i], fence)) {
          i += 1;
        }
        var pre = doc.createElement("pre");
        pre.className = "rc-md__pre";
        var code = doc.createElement("code");
        code.className = fence.lang ? "rc-md__code language-" + fence.lang : "rc-md__code";
        if (fence.lang) {
          code.setAttribute("data-lang", fence.lang);
        }
        code.appendChild(doc.createTextNode(codeLines.join("\n")));
        pre.appendChild(code);
        container.appendChild(pre);
        continue;
      }

      var heading = parseHeading(line);
      if (heading) {
        var h = doc.createElement("h" + heading.level);
        h.className = "rc-md__h rc-md__h" + heading.level;
        appendInline(h, heading.text, doc, false);
        container.appendChild(h);
        i += 1;
        continue;
      }

      if (HR_RE.test(line)) {
        var hr = doc.createElement("hr");
        hr.className = "rc-md__hr";
        container.appendChild(hr);
        i += 1;
        continue;
      }

      if (QUOTE_RE.test(line)) {
        var quoteLines = [];
        while (i < len) {
          var qm = QUOTE_RE.exec(lines[i]);
          if (!qm) break;
          quoteLines.push(qm[1]);
          i += 1;
        }
        var bq = doc.createElement("blockquote");
        bq.className = "rc-md__quote";
        renderBlocks(quoteLines, bq, doc);
        container.appendChild(bq);
        continue;
      }

      var firstItem = parseListItem(line);
      if (firstItem) {
        var baseIndent = firstItem.indent;
        var rootTag = firstItem.ordered ? "ol" : "ul";
        var rootList = doc.createElement(rootTag);
        rootList.className = "rc-md__list rc-md__list--" + rootTag;
        if (firstItem.ordered && firstItem.start !== 1) {
          rootList.setAttribute("start", String(firstItem.start));
        }

        var lastTopLi = null;
        var nestedList = null;
        var nestedOrdered = null;
        var activeLi = null;

        while (i < len) {
          var curLine = lines[i];
          if (curLine.trim() === "") {
            var nextParsed = i + 1 < len ? parseListItem(lines[i + 1]) : null;
            if (
              nextParsed &&
              (nextParsed.indent >= baseIndent + 2 || nextParsed.ordered === firstItem.ordered)
            ) {
              i += 1;
              continue;
            }
            break;
          }

          var item = parseListItem(curLine);
          if (item) {
            if (item.indent >= baseIndent + 2 && lastTopLi) {
              if (!nestedList || nestedOrdered !== item.ordered) {
                var subTag = item.ordered ? "ol" : "ul";
                nestedList = doc.createElement(subTag);
                nestedList.className = "rc-md__list rc-md__list--nested rc-md__list--" + subTag;
                if (item.ordered && item.start !== 1) {
                  nestedList.setAttribute("start", String(item.start));
                }
                lastTopLi.appendChild(nestedList);
                nestedOrdered = item.ordered;
              }
              var subLi = doc.createElement("li");
              subLi.className = "rc-md__li";
              appendInline(subLi, item.text, doc, false);
              nestedList.appendChild(subLi);
              activeLi = subLi;
              i += 1;
              continue;
            }

            if (item.indent < baseIndent + 2 && item.ordered !== firstItem.ordered) {
              break;
            }

            nestedList = null;
            nestedOrdered = null;
            var li = doc.createElement("li");
            li.className = "rc-md__li";
            appendInline(li, item.text, doc, false);
            rootList.appendChild(li);
            lastTopLi = li;
            activeLi = li;
            i += 1;
            continue;
          }

          if (isBlockBoundary(curLine)) {
            break;
          }

          if (activeLi) {
            activeLi.appendChild(doc.createElement("br"));
            appendInline(activeLi, curLine.trim(), doc, false);
            i += 1;
            continue;
          }
          break;
        }

        container.appendChild(rootList);
        continue;
      }

      var paraLines = [];
      while (i < len && !isBlockBoundary(lines[i])) {
        paraLines.push(lines[i]);
        i += 1;
      }
      if (paraLines.length > 0) {
        var p = doc.createElement("p");
        p.className = "rc-md__p";
        appendParagraphLines(p, paraLines, doc);
        container.appendChild(p);
      } else {
        i += 1;
      }
    }
  }

  function render(markdownText, doc) {
    var d = doc || (typeof document !== "undefined" ? document : null);
    if (!d) {
      throw new Error("RCMarkdown requires a document object");
    }
    var frag =
      typeof d.createDocumentFragment === "function"
        ? d.createDocumentFragment()
        : d.createElement("div");
    var raw = markdownText == null ? "" : String(markdownText);
    var normalized = raw.replace(/\r\n?/g, "\n");
    if (!normalized.trim()) {
      return frag;
    }
    renderBlocks(normalized.split("\n"), frag, d);
    return frag;
  }

  function renderTo(targetEl, markdownText) {
    if (!targetEl) return targetEl;
    var d = targetEl.ownerDocument || (typeof document !== "undefined" ? document : null);
    while (targetEl.firstChild) {
      targetEl.removeChild(targetEl.firstChild);
    }
    targetEl.textContent = "";
    var frag = render(markdownText, d);
    targetEl.appendChild(frag);
    return targetEl;
  }

  return {
    isSafeHttpsUrl: isSafeHttpsUrl,
    render: render,
    renderTo: renderTo
  };
});
