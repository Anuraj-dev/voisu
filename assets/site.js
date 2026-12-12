// Voisu site: install tabs, copy buttons and OS hints. Every page works
// without this file: tab panels render stacked with their own headings and
// the copy buttons stay hidden.
(function () {
  "use strict";

  var root = document.documentElement;
  root.classList.add("js");

  var ua = navigator.userAgent || "";
  var platform = (navigator.userAgentData && navigator.userAgentData.platform) || navigator.platform || "";
  var isWindows = /Win/i.test(platform) || /Windows/i.test(ua);
  var isLinux = !isWindows && /Linux|X11/i.test(platform + " " + ua) && !/Android/i.test(ua);
  var isMac = !isWindows && /Mac/i.test(platform) && !/iPhone|iPad/i.test(ua);
  var distro = /Ubuntu|Debian/i.test(ua) ? "debian" : /Fedora/i.test(ua) ? "fedora" : /Arch/i.test(ua) ? "arch" : "";

  // CSS keeps the sidebar visible on desktop and when scripts are disabled.
  var sidebar = document.getElementById("docs-nav");
  if (sidebar) {
    var toggle = document.createElement("button");
    toggle.type = "button";
    toggle.className = "docs-toggle";
    toggle.textContent = "Documentation";
    toggle.setAttribute("aria-controls", sidebar.id);
    toggle.setAttribute("aria-expanded", "false");
    toggle.addEventListener("click", function () {
      toggle.setAttribute("aria-expanded", toggle.getAttribute("aria-expanded") !== "true");
    });
    sidebar.before(toggle);
  }

  // ---- Tabs (WAI-ARIA tabs pattern, automatic activation) ----
  document.querySelectorAll("[data-tabs]").forEach(function (box) {
    var list = box.querySelector("[role=tablist]");
    var tabs = Array.prototype.slice.call(box.querySelectorAll("[role=tab]"));
    var panels = tabs.map(function (t) {
      return document.getElementById(t.getAttribute("aria-controls"));
    });

    function select(i, focus) {
      tabs.forEach(function (t, j) {
        var on = i === j;
        t.setAttribute("aria-selected", on ? "true" : "false");
        t.tabIndex = on ? 0 : -1;
        panels[j].hidden = !on;
      });
      if (focus) tabs[i].focus();
    }

    tabs.forEach(function (t, i) {
      t.addEventListener("click", function () {
        select(i, false);
      });
    });

    list.addEventListener("keydown", function (e) {
      var i = tabs.indexOf(document.activeElement);
      if (i < 0) return;
      var n = tabs.length;
      var next = null;
      if (e.key === "ArrowRight") next = (i + 1) % n;
      else if (e.key === "ArrowLeft") next = (i - 1 + n) % n;
      else if (e.key === "Home") next = 0;
      else if (e.key === "End") next = n - 1;
      if (next === null) return;
      e.preventDefault();
      select(next, true);
    });

    // Open linked panels before the browser scrolls, including on repeat clicks.
    function selectPanel(hash) {
      var i = panels.findIndex(function (panel) { return "#" + panel.id === hash; });
      if (i < 0) return false;
      select(i, false);
      return true;
    }

    if (!selectPanel(location.hash)) {
      var key = isWindows ? "windows" : isMac ? "macos" : distro;
      var want = tabs.findIndex(function (t) { return t.dataset.os === key; });
      select(want < 0 ? 0 : want, false);
    }

    window.addEventListener("hashchange", function () { selectPanel(location.hash); });
    document.querySelectorAll(".platforms a").forEach(function (link) {
      if (link.hasAttribute("data-linux") && distro) link.hash = "install-" + distro;
      link.addEventListener("click", function () { selectPanel(link.hash); });
    });
  });

  // Match the example to the platform.
  var demoKeys = document.querySelector("[data-keys]");
  if (demoKeys && isMac) demoKeys.innerHTML = "<kbd>Control</kbd><kbd>Option</kbd>";
  if (demoKeys && isLinux) demoKeys.innerHTML = "<kbd>Trigger key</kbd>";

  // ---- Copy buttons ----
  document.querySelectorAll(".code").forEach(function (block) {
    var pre = block.querySelector("pre");
    if (!pre) return;
    var btn = document.createElement("button");
    btn.type = "button";
    btn.className = "copy";
    btn.textContent = "Copy";
    btn.setAttribute("aria-label", "Copy to clipboard");
    block.appendChild(btn);

    btn.addEventListener("click", function () {
      // Copy what a person would type: skip prompt markers and comments.
      var clone = pre.cloneNode(true);
      clone.querySelectorAll(".p, .c").forEach(function (n) {
        n.remove();
      });
      var text = clone.textContent
        .split("\n")
        .filter(function (line) {
          return line.trim() !== "";
        })
        .join("\n");

      function done(ok) {
        btn.textContent = ok ? "Copied" : "Press Ctrl+C";
        btn.classList.toggle("ok", ok);
        setTimeout(function () {
          btn.textContent = "Copy";
          btn.classList.remove("ok");
        }, 1800);
      }

      if (navigator.clipboard && window.isSecureContext) {
        navigator.clipboard.writeText(text).then(
          function () {
            done(true);
          },
          function () {
            done(false);
          }
        );
      } else {
        var sel = window.getSelection();
        var range = document.createRange();
        range.selectNodeContents(pre);
        sel.removeAllRanges();
        sel.addRange(range);
        done(false);
      }
    });
  });
})();
