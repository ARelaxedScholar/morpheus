/**
 * Cloudflare Worker for https://getmorpheus.sh
 *
 * - CLI clients (`curl`, `wget`, `fetch`, `httpie`, PowerShell) or `/install.sh`
 *   receive https://getmorpheus.dev/install.sh directly with text/plain headers.
 * - Browsers are 302 redirected to https://getmorpheus.dev.
 */
export default {
  async fetch(request) {
    const url = new URL(request.url);
    const ua = (request.headers.get("user-agent") || "").toLowerCase();
    const isCli =
      ua.includes("curl") ||
      ua.includes("wget") ||
      ua.includes("httpie") ||
      ua.includes("libfetch") ||
      ua.includes("powershell");

    if (isCli || url.pathname === "/install" || url.pathname === "/install.sh") {
      const upstream = await fetch("https://getmorpheus.dev/install.sh", {
        cf: { cacheTtl: 300, cacheEverything: true },
      });
      return new Response(upstream.body, {
        status: upstream.status,
        headers: {
          "content-type": "text/plain; charset=utf-8",
          "cache-control": "public, max-age=300",
        },
      });
    }

    return Response.redirect(`https://getmorpheus.dev${url.pathname}${url.search}`, 302);
  },
};
