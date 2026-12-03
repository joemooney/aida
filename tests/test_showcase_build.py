"""Behavioral checks for read-only generated publication verification."""
# trace:TASK-B6B1278890774EF993D2EBC327862470-111 | ai:codex
from html.parser import HTMLParser
import json
import posixpath
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from urllib.parse import urljoin, urlsplit

REPO = Path(__file__).resolve().parents[1]


class ThemePickMarkup(HTMLParser):
    def __init__(self, page):
        super().__init__()
        self.page_url = page.as_uri()
        self.picks = []
        self.has_picker_header = False
        self.in_head = False
        self.head_scripts = []
        self.inert_depth = 0

    def handle_starttag(self, tag, attrs):
        if tag in ('template', 'noscript'):
            self.inert_depth += 1
        if self.inert_depth:
            return
        attributes = dict(attrs)
        if tag in ('head', 'body'):
            self.in_head = tag == 'head'
        if self.in_head and tag == 'script' and attributes.get('src'):
            url = urlsplit(urljoin(self.page_url, attributes['src'].strip()))._replace(query='', fragment='')
            if url.geturl() in (urljoin(self.page_url, 'theme.js'), urljoin(self.page_url, 'app.js')):
                self.head_scripts.append({**attributes, 'src': posixpath.basename(url.path)})
        if tag == 'header' and {'nav', 'guide-header', 'topbar'}.intersection(
            (attributes.get('class') or '').split()
        ):
            self.has_picker_header = True
        if 'data-theme-pick' in attributes:
            self.picks.append((tag, attributes))

    def handle_endtag(self, tag):
        if self.inert_depth and tag in ('template', 'noscript'):
            self.inert_depth -= 1
        if not self.inert_depth and tag == 'head':
            self.in_head = False


class ProductGlossaryTests(unittest.TestCase):
    # trace:STORY-2839 | ai:codex
    def test_delivery_terms_have_searchable_definitions(self):
        site = REPO / 'docs/showcase'
        index = (site / 'search-data.js').read_text().split('window.AIDA_DOCS = ', 1)[1]
        terms = [row for row in json.loads(index.strip().removesuffix(';'))
                 if row.get('kind') == 'term']
        page = (site / 'glossary.html').read_text()
        for title in ('Autoland (aida land)', 'Bisect', 'ci:full', 'Delta review',
                      'Deputy shell', 'Include gate paths (--include-gate-paths)',
                      'Merge train', 'Post-train pull', 'Ratchet', 'Rider'):
            with self.subTest(term=title):
                matches = [term for term in terms if term['title'] == title]
                self.assertEqual(len(matches), 1)
                path, anchor = matches[0]['url'].split('#')
                self.assertEqual(path, 'glossary.html')
                self.assertEqual(page.count(f'<h3 id="{anchor}">{title}</h3>'), 1)
                self.assertTrue(matches[0]['text'].strip())


class ShowcaseBuildTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.site = self.root / 'docs/showcase'
        self.site.mkdir(parents=True)
        for name in ('build.py', 'page-template.html', 'library-template.html'):
            shutil.copyfile(REPO / 'docs/showcase' / name, self.site / name)
        self.source = self.root / 'docs/guide.md'
        self.source.write_text('# Fixture guide\n\nRead [a linked label](elsewhere.md). C# and A > B. The phrase the source guide belongs here.\n')
        self.manifest = {'version': 1, 'pages': [{'source': 'guide.md', 'output': 'guide.html', 'label': 'Guide', 'category': 'human'}]}
        self.save_manifest()
        self.git('init', '-q')
        self.git('add', '.')
        self.build()
        self.git('add', '.')

    def git(self, *args):
        subprocess.run(['git', *args], cwd=self.root, check=True, capture_output=True)

    def save_manifest(self):
        (self.site / 'publication.json').write_text(json.dumps(self.manifest))

    def build(self, *args, expected=0):
        result = subprocess.run(['python3', str(self.site / 'build.py'), *args], cwd=self.root, capture_output=True, text=True)
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        return result

    def snapshot(self):
        return {p.relative_to(self.site): (p.read_bytes(), p.stat().st_mtime_ns) for p in self.site.rglob('*') if p.is_file()}

    # trace:STORY-1651 | ai:codex
    def test_moved_advanced_guide_resolves_figures_from_source_directory(self):
        advanced = self.root / 'docs/advanced'
        advanced.mkdir()
        self.source.rename(advanced / 'guide.md')
        self.source = advanced / 'guide.md'
        self.source.write_text('# Moved guide\n\n![Diagram](../showcase/assets/example.svg)\n')
        assets = self.site / 'assets'
        assets.mkdir()
        (assets / 'example.svg').write_text('<svg xmlns="http://www.w3.org/2000/svg"><title>Example</title></svg>')
        self.manifest['pages'][0]['source'] = 'advanced/guide.md'
        self.save_manifest()
        self.git('add', '.')
        self.build()
        self.assertIn('src="assets/example.svg"', (self.site / 'guide.html').read_text())
        self.build('--check')

    def test_clean_check_and_rebuild_are_stable(self):
        before = self.snapshot()
        self.build('--check')
        self.assertEqual(before, self.snapshot())
        self.build()
        self.assertEqual({p: b for p, (b, _) in before.items()}, {p: b for p, (b, _) in self.snapshot().items()})

    def test_check_names_all_drift_and_never_writes(self):
        self.source.write_text(self.source.read_text() + '\nChanged source.\n')
        before = self.snapshot()
        result = self.build('--check', expected=1)
        for name in ('guide.html', 'library.html', 'search-data.js'):
            self.assertIn('docs/showcase/' + name, result.stderr)
        self.assertEqual(before, self.snapshot())

    def test_missing_tracked_output_is_reported_without_recreation(self):
        (self.site / 'guide.html').unlink()
        before = self.snapshot()
        self.assertIn('guide.html', self.build('--check', expected=1).stderr)
        self.assertEqual(before, self.snapshot())

    def test_reserved_and_duplicate_outputs_refuse_before_writes(self):
        for output in ('index.html', 'library.html', 'guide.html'):
            with self.subTest(output=output):
                self.manifest['pages'] = [self.manifest['pages'][0], {**self.manifest['pages'][0], 'output': output}]
                self.save_manifest()
                before = self.snapshot()
                self.assertIn('Duplicate or reserved output', self.build(expected=1).stderr)
                self.assertEqual(before, self.snapshot())

    def test_search_keeps_punctuation_and_link_labels(self):
        script = (self.site / 'search-data.js').read_text()
        records = json.loads(script.split('window.AIDA_DOCS = ', 1)[1].removesuffix(';\n'))
        text = records[0]['text']
        self.assertIn('a linked label', text)
        self.assertNotIn('elsewhere.md', text)
        self.assertIn('C# and A > B', text)
        self.assertNotIn('[', text)

    def test_footer_provenance_only_changes_placeholder(self):
        # A phrase in library content must survive substitution unchanged.
        template = self.site / 'library-template.html'
        template.write_text(template.read_text() + '<p>the source guide</p>')
        self.build()
        library = (self.site / 'library.html').read_text()
        self.assertIn('<p>the source guide</p>', library)
        self.assertIn('the publication manifest</a>', library)
        guide = (self.site / 'guide.html').read_text()
        self.assertIn('the source guide belongs here.', guide)
        self.assertIn('the source guide</a>', guide)

    # trace:TASK-HOME-128 | ai:codex
    def test_graphic_description_follows_source_heading(self):
        assets = self.site / 'assets'
        assets.mkdir()
        (assets / 'guide.svg').write_text('<svg xmlns="http://www.w3.org/2000/svg"><title>Scope &amp; choices</title><desc>A &lt; B; distinct authority.</desc></svg>')
        self.build()
        page = (self.site / 'guide.html').read_text()
        self.assertIn('alt="Scope &amp; choices. A &lt; B; distinct authority."', page)
        self.assertLess(page.index('</h1>'), page.index('<figure>'))
        self.build('--check')

    # trace:TASK-B6B1278890774EF993D2EBC327862470-277 | ai:claude
    def test_body_figure_uses_svg_text_and_stays_out_of_search_markup(self):
        assets = self.site / 'assets'
        assets.mkdir()
        (assets / 'race.svg').write_text('<svg xmlns="http://www.w3.org/2000/svg"><title>Two pushes</title><desc>One wins.</desc></svg>')
        self.source.write_text('# Fixture guide\n\nBefore.\n\n![Race diagram](showcase/assets/race.svg)\n\nAfter.\n')
        self.build()
        page = (self.site / 'guide.html').read_text()
        self.assertIn('<figure><img class="guide-graphic" src="assets/race.svg" alt="Two pushes. One wins."></figure>', page)
        self.assertLess(page.index('Before.'), page.index('<figure>'))
        self.assertLess(page.index('<figure>'), page.index('After.'))
        script = (self.site / 'search-data.js').read_text()
        self.assertIn('Before. Race diagram After.', script)
        self.assertNotIn('race.svg', script)

    def test_body_figure_refuses_missing_or_foreign_assets(self):
        for line in ('![Gone](showcase/assets/gone.svg)', '![Remote](https://example.com/x.svg)'):
            with self.subTest(line=line):
                self.source.write_text('# Fixture guide\n\n' + line + '\n')
                before = self.snapshot()
                self.build(expected=1)
                self.assertEqual(before, self.snapshot())

    # trace:STORY-2219 | ai:claude
    def add_glossary(self, directory='aida-core/templates/.aida/discipline'):
        folder = self.root / directory
        folder.mkdir(parents=True, exist_ok=True)
        (folder / 'product-glossary.md').write_text(
            '# Product glossary\n\nIntro.\n\n## Terms\n\n'
            '### Merge hold\n\nA stop on a pull request. See [the guide](../../../../docs/guide.md#fixture-guide) and [hub](#hub).\n\n'
            '### Hub\n\nA Git server.\n\n'
            '## How to add a term\n\nAdd a heading.\n')
        source = posixpath.relpath(str(folder / 'product-glossary.md'), str(self.root / 'docs'))
        self.manifest['pages'].append({'source': source, 'output': 'glossary.html', 'label': 'Glossary', 'category': 'human', 'glossary': True})
        self.save_manifest()
        self.git('add', '.')

    def records(self):
        script = (self.site / 'search-data.js').read_text()
        return json.loads(script.split('window.AIDA_DOCS = ', 1)[1].removesuffix(';\n'))

    def test_glossary_renders_term_anchors_search_records_and_library_cards(self):
        self.add_glossary()
        self.source.write_text('# Fixture guide\n\nA [merge hold](../aida-core/templates/.aida/discipline/product-glossary.md#merge-hold) stops a merge.\n')
        self.git('add', '.')
        self.build()
        page = (self.site / 'glossary.html').read_text()
        for anchor in ('merge-hold', 'hub'):
            self.assertIn(f'<h3 id="{anchor}">', page)
        # Links resolve from the template master, not from docs/.
        self.assertIn('<a href="guide.html#fixture-guide">the guide</a>', page)
        self.assertIn('<a href="#hub">hub</a>', page)
        # A guide links the glossary source to its published anchor.
        self.assertIn('<a href="glossary.html#merge-hold">merge hold</a>', (self.site / 'guide.html').read_text())
        terms = [r for r in self.records() if r.get('kind') == 'term']
        self.assertEqual([(t['title'], t['url']) for t in terms], [('Merge hold', 'glossary.html#merge-hold'), ('Hub', 'glossary.html#hub')])
        self.assertEqual(terms[0]['text'], 'A stop on a pull request. See the guide and hub.')
        self.assertNotIn('Add a heading', ' '.join(t['text'] for t in terms))
        library = (self.site / 'library.html').read_text()
        self.assertIn('<a href="glossary.html">Product glossary</a>', library)
        self.assertIn('data-url="glossary.html#hub" data-category="human" data-term hidden', library)
        self.git('add', '.')
        self.build('--check')

    def test_glossary_source_outside_the_discipline_pack_is_refused(self):
        self.add_glossary('elsewhere')
        before = self.snapshot()
        self.assertIn('glossary source must be in', self.build(expected=1).stderr)
        self.assertEqual(before, self.snapshot())

    def test_non_glossary_source_outside_docs_is_refused(self):
        self.add_glossary()
        self.manifest['pages'][-1].pop('glossary')
        self.save_manifest()
        before = self.snapshot()
        self.build(expected=1)
        self.assertEqual(before, self.snapshot())

    # trace:STORY-2839 | ai:claude
    def build_table(self, markdown):
        self.source.write_text('# Fixture guide\n\n' + markdown)
        self.git('add', '.')
        self.build()
        self.git('add', '.')
        self.build('--check')
        return (self.site / 'guide.html').read_text()

    def search_record(self):
        index = (self.site / 'search-data.js').read_text().split('window.AIDA_DOCS = ', 1)[1]
        return json.loads(index.strip().removesuffix(';'))[0]['text']

    def test_markdown_tables_render_headers_cells_and_links(self):
        page = self.build_table(
            '| Step | Role |\n'
            '| --- | :-: |\n'
            '| `aida approve` | [advisor](elsewhere.md) |\n'
            '| short |\n'
            '\nAfter the table.\n')
        self.assertIn('<div class="table-wrap"><table><thead><tr><th>Step</th><th>Role</th></tr></thead>'
                      '<tbody><tr><td><code>aida approve</code></td><td><a href="../elsewhere.md">advisor</a></td></tr>'
                      '<tr><td>short</td><td></td></tr></tbody></table></div>\n<p>After the table.</p>', page)
        self.assertEqual(self.search_record(), 'Fixture guide Step Role aida approve advisor short After the table.')

    def test_table_cells_are_html_escaped(self):
        page = self.build_table(
            '| Cell | Note |\n'
            '| --- | --- |\n'
            '| <b>bold</b> | <script>alert(1)</script> |\n')
        self.assertIn('<td>&lt;b&gt;bold&lt;/b&gt;</td><td>&lt;script&gt;alert(1)&lt;/script&gt;</td>', page)
        self.assertNotIn('<b>bold</b>', page)
        self.assertNotIn('<script>alert', page)

    def test_escaped_pipe_stays_inside_one_cell(self):
        page = self.build_table(
            '| Command | Meaning |\n'
            '| --- | --- |\n'
            r'| `a \| b` | either a \| b |' '\n')
        self.assertIn('<tbody><tr><td><code>a | b</code></td><td>either a | b</td></tr></tbody>', page)
        self.assertIn('a | b either a | b', self.search_record())

    def test_pipe_lines_without_a_separator_stay_paragraphs(self):
        page = self.build_table('| not | a table |\n| still | prose |\n\n| a | b |\n| --- |\n')
        self.assertNotIn('<table>', page)
        self.assertIn('<p>| not | a table | | still | prose |</p>', page)

    # trace:STORY-2839 | ai:claude
    def refused(self, markdown):
        self.source.write_text('# Fixture guide\n\n' + markdown)
        before = self.snapshot()
        stderr = self.build(expected=1).stderr
        self.assertEqual(before, self.snapshot())
        return stderr

    def relative_source(self):
        return self.source.relative_to(self.root).as_posix()

    def test_nested_list_item_is_refused_naming_file_and_line(self):
        for marker in ('  - child', '    * child', '  1. child'):
            with self.subTest(marker=marker):
                stderr = self.refused('- parent\n' + marker + '\n')
                self.assertIn(self.relative_source() + ':4: nested list items are not rendered', stderr)

    def test_single_asterisk_emphasis_is_refused_naming_file_and_line(self):
        for text in ('An *"emphasised"* example.', 'Ends with stray* mark.', '- item *em*'):
            with self.subTest(text=text):
                stderr = self.refused('Intro.\n\n' + text + '\n')
                self.assertIn(self.relative_source() + ':5: single-asterisk emphasis is not rendered', stderr)

    def test_bold_code_spans_fences_and_bullets_with_asterisks_still_build(self):
        page = self.build_table('* **bold** item with `glob*` and `*em*`\n\n'
                                '```\n  - nested in code\n*literal*\n```\n\nA 5 * 3 product.\n')
        self.assertIn('<li><strong>bold</strong> item with <code>glob*</code> and <code>*em*</code></li>', page)
        self.assertIn('  - nested in code\n*literal*', page)

    def test_header_groups_pages_into_dropdowns_and_marks_the_current_one(self):
        self.manifest['pages'][0]['output'] = 'workflow.html'
        self.manifest['pages'].append({'source': 'guide.md', 'output': 'trust.html', 'label': 'Trust & evidence', 'category': 'human'})
        self.save_manifest()
        (self.site / 'code-review.html').write_text('<p>static</p>')
        self.git('add', '.')
        self.build()
        page = (self.site / 'workflow.html').read_text()
        how = ('<div class="nav-group nav-group-active"><button type="button" class="nav-trigger" aria-expanded="false">'
               'How it works <span class="nav-caret" aria-hidden="true">▾</span></button>'
               '<div class="nav-menu"><a href="workflow.html" aria-current="page">Guide</a><a href="code-review.html">Code review</a></div></div>')
        self.assertIn(how, page)
        self.assertIn('<div class="nav-group"><button type="button" class="nav-trigger" aria-expanded="false">Governance', page)
        self.assertIn('<a href="trust.html">Trust &amp; evidence</a>', page)
        self.assertNotIn('Operations', page)
        self.assertNotIn('engineering-audit.html', page)
        library = (self.site / 'library.html').read_text()
        self.assertIn('Reference <span class="nav-caret" aria-hidden="true">▾</span></button><div class="nav-menu"><a href="library.html" aria-current="page">Library</a></div>', library)

    # trace:TASK-HOME-1847 | ai:codex
    @unittest.skipUnless(shutil.which('node'), 'Node is needed for the DOM fixture')
    def test_navigation_works_without_theme_script(self):
        script = r"""
const fs = require('node:fs'), vm = require('node:vm'), assert = require('node:assert/strict');
const trigger = new EventTarget();
trigger.setAttribute = (key, value) => attributes.set(key, value);
const attributes = new Map([['aria-expanded', 'false']]);
const menuLink = {};
const document = new EventTarget();
document.activeElement = menuLink;
trigger.focus = () => { document.activeElement = trigger; };
const group = {
  querySelector: selector => selector === '.nav-trigger' ? trigger : null,
  toggleAttribute: (key, open) => { if (open) attributes.set(key, ''); else attributes.delete(key); },
  hasAttribute: key => attributes.has(key),
  contains: element => element === menuLink,
};
document.querySelectorAll = selector => selector === '.nav-group' ? [group] : [];
document.getElementById = () => null;
vm.runInNewContext(fs.readFileSync('app.js', 'utf8'), {document});

trigger.dispatchEvent(new Event('click'));
assert.equal(group.hasAttribute('data-open'), true);
assert.equal(attributes.get('aria-expanded'), 'true');
document.dispatchEvent(Object.assign(new Event('keydown'), {key: 'Escape'}));
assert.equal(group.hasAttribute('data-open'), false);
assert.equal(attributes.get('aria-expanded'), 'false');
assert.equal(document.activeElement, trigger);
"""
        subprocess.run(['node', '-e', script], cwd=REPO / 'docs/showcase', check=True)

    def test_misordered_relative_head_script_is_detected(self):
        markup = ThemePickMarkup(self.site / 'index.html')
        markup.feed('<head><script src="./app.js"></script><script src="../showcase/theme.js?v=1#init"></script>'
                    '<script src="app.js" defer></script></head>')
        self.assertEqual([attrs['src'] for attrs in markup.head_scripts], ['app.js', 'theme.js', 'app.js'])

    # trace:TASK-HOME-1742 | ai:codex
    # trace:TASK-HOME-1744 | ai:codex
    # trace:TASK-3770 | ai:codex
    @unittest.skipUnless(shutil.which('node'), 'Node is needed for the DOM fixture')
    def test_system_theme_survives_navigation_and_reload(self):
        showcase = REPO / 'docs/showcase'
        published = {}
        for page in sorted(showcase.glob('*.html')):
            if page.stem.endswith('-template'):
                continue
            markup = ThemePickMarkup(page)
            markup.feed(page.read_text())
            # Shared picker headers keep a page covered if all its controls disappear.
            if markup.picks or markup.has_picker_header:
                published[page] = markup
        self.assertTrue(published)
        self.assertIn(showcase / 'index.html', published)
        pages = dict(published)
        for name in ('guide.html', 'library.html'):
            page = self.site / name
            pages[page] = ThemePickMarkup(page)
            pages[page].feed(page.read_text())
        inline_pages = ('code-review.html', 'features.html', 'about.html',
                        'engineering-audit.html', 'reviewbench-report.html')
        for name in inline_pages:
            self.assertIn(showcase / name, published)
        fixtures = {}
        for page, markup in pages.items():
            with self.subTest(page=page.name):
                self.assertCountEqual(
                    [(tag, attrs.get('type'), attrs.get('data-theme-pick'),
                      attrs.get('aria-label'), attrs.get('aria-pressed')) for tag, attrs in markup.picks],
                    [('button', 'button', pref, pref.title() + ' theme', 'false')
                     for pref in ('light', 'dark', 'system')],
                )
                head_scripts = [attrs['src'] for attrs in markup.head_scripts]
                expected = ['theme.js', 'app.js'] if page.name not in inline_pages else []
                if page.name == 'about.html':
                    expected = ['theme.js']
                self.assertEqual(head_scripts, expected)
                for attrs in markup.head_scripts:
                    self.assertFalse({'async', 'nomodule'}.intersection(attrs), attrs)
                    self.assertIn((attrs.get('type') or '').strip().lower(), ('', 'text/javascript'))
                    self.assertEqual('defer' in attrs, attrs['src'] == 'app.js')
                fixtures[str(page)] = {'buttons': [attrs for _, attrs in markup.picks],
                                       'headScripts': head_scripts}

        script = r"""
const fs = require('node:fs'), vm = require('node:vm'), assert = require('node:assert/strict');
const read = name => fs.readFileSync(name, 'utf8');
const fixtures = JSON.parse(process.argv[1]);
const workflow = process.argv[2];
const store = new Map();
const writes = [];
const storage = {
  getItem: key => store.get(key) ?? null,
  setItem(key, value) { writes.push([key, value]); store.set(key, value); },
};
// trace:TASK-b6b1278890774ef993d2ebc327862470-1848 | ai:codex
const blockedStorage = {
  getItem() { throw new Error('Storage unavailable'); },
  setItem() { throw new Error('Storage unavailable'); }
};
function load(page, dark, localStorage = storage) {
  const {buttons, headScripts} = fixtures[page];
  const picks = buttons.map(attrs => {
    const attributes = new Map(Object.entries(attrs));
    const button = new EventTarget();
    button.getAttribute = key => attributes.get(key) ?? null;
    button.setAttribute = (key, value) => attributes.set(key, String(value));
    return button;
  });
  const root = {setAttribute(k, v) { this[k] = v; }, getAttribute(k) { return this[k]; }};
  const media = new EventTarget();
  media.matches = dark;
  const document = {documentElement: root, getElementById: () => null, addEventListener() {},
    querySelectorAll: q => q === '[data-theme-pick]' ? picks : []};
  const window = {matchMedia(query) {
    assert.equal(query, '(prefers-color-scheme: dark)', page);
    return media;
  }};
  const ctx = vm.createContext({document, localStorage, window});
  for (const src of headScripts) {
    vm.runInContext(read(src), ctx, {filename: src});
    if (src === 'theme.js' && localStorage === storage && store.get('aida-theme') === 'system' && dark) {
      assert.equal(root.getAttribute('data-theme'), 'terminal', page + ' before picker setup');
    }
  }
  if (!headScripts.includes('app.js')) {
    const html = read(page);
    const start = html.indexOf('const themePicks');
    const end = html.indexOf('\n  }', html.indexOf("mql.addEventListener('change'", start));
    vm.runInContext(html.slice(start, end + 4), ctx);
  }
  return {
    click(choice) {
      const button = picks.find(pick => pick.getAttribute('data-theme-pick') === choice);
      button.dispatchEvent(new Event('click'));
    },
    changeScheme(dark) {
      media.matches = dark;
      media.dispatchEvent(new Event('change'));
    },
    assertTheme(choice, palette) {
      assert.equal(root.getAttribute('data-theme'), palette, page);
      for (const pick of picks) {
        const value = pick.getAttribute('data-theme-pick');
        assert.equal(pick.getAttribute('aria-pressed'), String(value === choice), page + ' ' + value);
      }
    },
  };
}
for (const page of Object.keys(fixtures)) {
  store.clear();
  writes.length = 0;
  const source = load(page, true);
  source.assertTheme('light', 'paper');
  source.click('dark');
  source.changeScheme(false);
  source.assertTheme('dark', 'terminal');
  source.click('light');
  source.assertTheme('light', 'paper');
  source.changeScheme(true);
  source.assertTheme('light', 'paper');
  source.changeScheme(false);
  source.click('system');
  source.assertTheme('system', 'paper');
  source.changeScheme(true);
  source.assertTheme('system', 'terminal');

  const destination = load(workflow, true);
  destination.assertTheme('system', 'terminal');
  destination.changeScheme(false);
  destination.assertTheme('system', 'paper');
  load(page, true).assertTheme('system', 'terminal');
  assert.deepEqual(writes, ['dark', 'light', 'system'].map(choice => ['aida-theme', choice]), page);
}
for (const page of process.argv.slice(3)) {
  const source = load(page, true, blockedStorage);
  source.click('system');
  source.assertTheme('system', 'terminal');
  source.changeScheme(false);
  source.assertTheme('system', 'paper');
  source.changeScheme(true);
  source.assertTheme('system', 'terminal');
  source.click('light');
  source.changeScheme(true);
  source.assertTheme('light', 'paper');
}
"""
        subprocess.run(['node', '-e', script, json.dumps(fixtures), str(showcase / 'workflow.html'),
                        *(str(showcase / name) for name in inline_pages)],
                       cwd=showcase, check=True)
        self.assertNotIn('innerHTML', (REPO / 'docs/showcase/app.js').read_text())

    @unittest.skipUnless(shutil.which('node'), 'Node is needed for the DOM fixture')
    def test_term_cards_show_only_for_a_search(self):
        script = r'''
const fs = require('node:fs');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const entries = [{url: 'guide.html', category: 'human', text: 'guide about review'}, {url: 'glossary.html#hub', category: 'human', kind: 'term', text: 'A Git server for review'}];
const cards = entries.map(entry => ({dataset: entry.kind ? {url: entry.url, term: ''} : {url: entry.url}, querySelector: () => ({textContent: ''})}));
const nodes = Object.fromEntries(['library-search', 'query', 'category', 'search-status', 'search-empty'].map(id => [id, {value: '', addEventListener() {}}]));
nodes.category.value = 'all';
const context = {window: {AIDA_DOCS: entries}, document: {getElementById: id => nodes[id], querySelectorAll: () => cards}, setTimeout};
vm.createContext(context);
vm.runInContext(fs.readFileSync(process.argv[1], 'utf8'), context);
assert.equal(cards[0].hidden, false);
assert.equal(cards[1].hidden, true);
nodes.query.value = 'review'; vm.runInContext('filterGuides()', context);
assert.equal(cards[1].hidden, false);
assert.equal(nodes['search-status'].textContent, '2 matching results.');
'''
        subprocess.run(['node', '-e', script, str(REPO / 'docs/showcase/library.js')], check=True, capture_output=True)

    @unittest.skipUnless(shutil.which('node'), 'Node is needed for the DOM fixture')
    def test_unicode_excerpt_and_literal_query(self):
        script = r'''
const fs = require('node:fs');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const excerpt = {textContent: ''};
const entry = {url: 'guide.html', category: 'human', text: 'İ'.repeat(70) + ' needle literal [x] tail'};
const card = {dataset: {url: entry.url}, querySelector: () => excerpt};
const nodes = Object.fromEntries(['library-search', 'query', 'category', 'search-status', 'search-empty'].map(id => [id, {value: '', addEventListener() {}}]));
nodes.category.value = 'all'; nodes.query.value = 'needle';
const context = {window: {AIDA_DOCS: [entry]}, document: {getElementById: id => nodes[id], querySelectorAll: () => [card]}, setTimeout};
vm.createContext(context);
vm.runInContext(fs.readFileSync(process.argv[1], 'utf8'), context);
assert.equal(excerpt.textContent, '…' + entry.text.slice(entry.text.indexOf('needle') - 45) + '…');
nodes.query.value = '[x]'; vm.runInContext('filterGuides()', context);
assert.equal(card.hidden, false);
assert.ok(excerpt.textContent.includes('[x]'));
'''
        subprocess.run(['node', '-e', script, str(REPO / 'docs/showcase/library.js')], check=True, capture_output=True)


if __name__ == '__main__':
    unittest.main()
