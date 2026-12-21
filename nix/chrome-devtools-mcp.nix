{
  lib,
  stdenvNoCC,
  fetchzip,
  makeWrapper,
  nodejs,
}:

let
  # Where the npm package keeps the compiled server.
  srcDir = "out/Default/gen/src";
in
stdenvNoCC.mkDerivation rec {
  pname = "chrome-devtools-mcp";
  version = "1.17.0";

  src = fetchzip {
    name = "${pname}-${version}.tgz";
    url = "https://registry.npmjs.org/${pname}/-/${pname}-${version}.tgz";
    extension = "tar.gz";
    hash = "sha256-e1rQfBjlCskSErZyNhObpNL/7b83WNnJCAcPfqhh4EQ=";
  };

  nativeBuildInputs = [ makeWrapper ];

  # protocolTimeout: upstream leaves Puppeteer's protocolTimeout at 180 seconds.
  # A shared Chrome can exceed that while another session runs a heavy CDP
  # command, so the default matches the broker's 300-second heavy-tool timeout.
  # The environment variable remains available for callers that need another
  # value.
  #
  # page_id_for_target: the broker opens each session's tab itself over CDP and
  # asks this tool which page id MCP gave the tab. The tool reads the page
  # registry that MCP fills on `targetcreated` and runs outside the task queues
  # (browserless, concurrency 'none'), so a new session does not wait behind
  # whole-browser tools such as new_page. It also starts focus emulation for
  # the tab, as new_page does. It connects MCP to the browser first, like any
  # browser tool, so the registry includes tabs opened before the connection.
  postPatch = ''
    substituteInPlace ${srcDir}/BrowserManager.js \
      --replace-fail 'const connectOptions = {' \
        'const connectOptions = {
        protocolTimeout: Number(process.env.CHROME_DEVTOOLS_MCP_PROTOCOL_TIMEOUT_MS ?? 300000),'
    printf '\n' >> ${srcDir}/tools/pages.js
    cat >> ${srcDir}/tools/pages.js <<'EOF'
    export const pageIdForTarget = defineBrowserlessTool(() => ({
        name: 'page_id_for_target',
        description: 'Get the page ID of the tab with the given CDP target ID.',
        annotations: {
            category: ToolCategory.NAVIGATION,
            readOnlyHint: true,
        },
        schema: {
            targetId: zod.string().describe('CDP target ID of the tab.'),
        },
        blockedByDialog: false,
        verifyFilesSchema: {},
        handler: async (request, response, context) => {
            await context.ensureBrowser();
            const page = context
                .getPages()
                .find(mcpPage => !mcpPage.isClosed() && mcpPage.targetId === request.params.targetId);
            if (!page) {
                throw new Error(`No page with target ID ''${request.params.targetId}`);
            }
            await page.init({ emulateFocus: true });
            response.appendResponseLine(`Page ID: ''${page.id}`);
        },
    }));
    EOF
    substituteInPlace ${srcDir}/tools/pages.js \
      --replace-fail 'import { CLOSE_PAGE_ERROR, definePageTool, defineTool, timeoutSchema, }' \
        'import { CLOSE_PAGE_ERROR, defineBrowserlessTool, definePageTool, defineTool, timeoutSchema, }'
  '';

  installPhase = ''
    runHook preInstall
    mkdir -p $out/lib/${pname}
    cp -r . $out/lib/${pname}
    makeWrapper ${nodejs}/bin/node $out/bin/${pname} \
      --add-flags $out/lib/${pname}/${srcDir}/bin/chrome-devtools-mcp.js
    runHook postInstall
  '';

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    $out/bin/${pname} --version | grep -F ${version}
    grep -F "name: 'page_id_for_target'" $out/lib/${pname}/${srcDir}/tools/pages.js
    # The daemon mirrors the tool queues from this file (src/mcp.rs).
    ${nodejs}/bin/node ${./mcp-tool-queues.mjs} $out/lib/${pname} > queues.json
    diff -u ${./mcp-tool-queues.json} queues.json
    runHook postInstallCheck
  '';

  meta = {
    description = "MCP server exposing Chrome DevTools capabilities to AI coding assistants";
    homepage = "https://github.com/ChromeDevTools/chrome-devtools-mcp";
    license = lib.licenses.asl20;
    mainProgram = pname;
    platforms = lib.platforms.unix;
  };
}
