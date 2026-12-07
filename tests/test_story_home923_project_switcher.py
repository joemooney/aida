import pathlib, re, subprocess, unittest

HTML = pathlib.Path(__file__).resolve().parent.parent / "aida-cli-lib" / "src" / "review_workbench.html"

class TestStoryHome923UrlProjectsJs(unittest.TestCase):
    def test_api_base_prefix_link_menu_and_beforeunload(self):
        html = HTML.read_text(encoding="utf-8")
        self.assertNotIn("/api/select-project", html); self.assertIn('href="${projectApiBase()}/api/export/html"', html)
        self.assertIn('class="dropdown-wrap" id="projectSwitcherWrap"', html)
        s = re.search(r"<script>([\s\S]*?)</script>", html).group(1)
        fn = lambda n, a=0: re.search(rf"{'async ' if a else ''}function {n}\([^)]*\)\s*\{{[\s\S]*?\n\}}", s).group(0)
        js = "\n".join([
            'const urls=[],listEl={innerHTML:""},menuEl={open:true,classList:{remove(){menuEl.open=false;}}};',
            'global.location={pathname:"/p/0123456789abcdef/"}; global.fetch=async u=>(urls.push(u),{ok:true,status:200,text:async()=>"{\\"ok\\":true}"});',
            'global.document={getElementById:id=>id==="projectMenuList"?listEl:id==="projectMenu"?menuEl:null}; const app={editingId:null,lineCommentComposer:null,lineCommentDraft:"",projects:[]}; function resetExplorer(){}',
            *[fn(n, a) for n, a in [("escapeHtml", 0), ("projectApiBase", 0), ("hasUnsavedWorkbenchDraft", 0), ("apiJson", 1), ("apiText", 1), ("renderProjectMenu", 0)]],
            '(async()=>{ await apiJson("GET","/api/state"); await apiText("/api/export/markdown");',
            '  if(urls[0]!=="/p/0123456789abcdef/api/state"||urls[1]!=="/p/0123456789abcdef/api/export/markdown") throw new Error(urls);',
            '  app.projects=[{name:"a",url:"/",branch:"main",path_display:"/a"}]; app.editingId=1; app.lineCommentComposer={path:"a.rs",line:1}; app.lineCommentDraft="solo";',
            '  renderProjectMenu(); if(menuEl.open||listEl.innerHTML!==""||hasUnsavedWorkbenchDraft()) throw new Error("solo must not show menu or prompt");',
            '  app.editingId=null; app.lineCommentComposer=null; app.lineCommentDraft="";',
            '  app.projects.push({name:"b",url:"/p/0123456789abcdef/",branch:"dev",path_display:"/b"}); renderProjectMenu(); if(!listEl.innerHTML.includes(\'href="/p/0123456789abcdef/"\')||!listEl.innerHTML.includes("✓ b")) throw new Error("link");',
            '  if(hasUnsavedWorkbenchDraft()) throw new Error("clean"); app.editingId=1; if(!hasUnsavedWorkbenchDraft()) throw new Error("fix");',
            '  app.editingId=null; app.lineCommentComposer={path:"a.rs",line:1}; app.lineCommentDraft="  "; if(hasUnsavedWorkbenchDraft()) throw new Error("blank");',
            '  app.lineCommentDraft="note"; if(!hasUnsavedWorkbenchDraft()) throw new Error("comment"); console.log("PASS"); })().catch(e=>(console.error(e),process.exit(1)));',
        ])
        r = subprocess.run(["node", "-e", js], capture_output=True, text=True, check=False)
        self.assertEqual(r.returncode, 0, f"{r.stdout}\n{r.stderr}"); self.assertIn("PASS", r.stdout)
