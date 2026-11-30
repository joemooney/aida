#!/usr/bin/env python3
"""Render the explicitly selected product guides; Python stdlib only.

This deliberately supports headings, paragraphs, quotes, lists, fenced code,
links, bold and inline code. Source Markdown remains authoritative.
"""
# trace:TASK-B6B1278890774EF993D2EBC327862470-106 | ai:codex
import argparse
import html
import hashlib
import json
import posixpath
import subprocess
import re
import xml.etree.ElementTree as ET
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SITE = ROOT / 'docs/showcase'
# trace:TASK-B6B1278890774EF993D2EBC327862470-111 | ai:codex
MANIFEST = json.loads((SITE / 'publication.json').read_text())
PAGES = [(p['source'], p['output'], p['label']) for p in MANIFEST['pages']]
# trace:STORY-2219 | ai:claude
# The product glossary's single source is the discipline-pack template master,
# which the CLI glossary embeds too, so it is the one source allowed outside
# docs/. Every other selected source must live under docs/.
GLOSSARY_SOURCE_DIR = ROOT / 'aida-core/templates/.aida/discipline'

# trace:STORY-2839 | ai:claude
# Guide headers group pages into dropdown menus; unlisted pages stay direct links.
NAV_GROUPS = {
    'How it works': ('workflow.html', 'autonomy.html', 'capabilities.html', 'code-review.html'),
    'Governance': ('authority.html', 'trust.html', 'metrics.html', 'engineering-audit.html'),
    'Operations': ('setup.html', 'configuration.html', 'integrations.html', 'air-gapped.html'),
    'Reference': ('library.html', 'glossary.html', 'features.html', 'executive-brief.html', 'about.html'),
}
# Hand-written pages outside the manifest; linked only when present on disk.
EXTRA_NAV_PAGES = (('code-review.html', 'Code review'), ('engineering-audit.html', 'Engineering audit'),
                   ('features.html', 'All features'), ('executive-brief.html', 'Executive brief'),
                   ('about.html', 'About & methodology'))


def nav_link(dest, label, current):
    return f'<a href="{dest}"' + (' aria-current="page"' if dest == current else '') + f'>{html.escape(label)}</a>'


def build_nav(current):
    """Render direct links, then one dropdown per non-empty NAV_GROUPS entry."""
    labels = {'library.html': 'Library', **{dest: label for _, dest, label in PAGES}}
    labels.update((dest, label) for dest, label in EXTRA_NAV_PAGES if (SITE / dest).is_file())
    grouped = {dest for dests in NAV_GROUPS.values() for dest in dests}
    parts = [nav_link(dest, label, current) for dest, label in labels.items() if dest not in grouped]
    for group, dests in NAV_GROUPS.items():
        links = ''.join(nav_link(dest, labels[dest], current) for dest in dests if dest in labels)
        if not links:
            continue
        active = ' nav-group-active' if current in dests else ''
        parts.append(f'<div class="nav-group{active}"><button type="button" class="nav-trigger" aria-expanded="false">'
                     f'{html.escape(group)} <span class="nav-caret" aria-hidden="true">▾</span></button>'
                     f'<div class="nav-menu">{links}</div></div>')
    return ''.join(parts)


def slug(title):
    return re.sub(r'[^a-z0-9 -]', '', title.lower()).replace(' ', '-')


def inline(text, base='.'):
    """Render inline Markdown; `base` is the source's directory relative to docs/."""
    text = html.escape(text)
    text = re.sub(r'`([^`]+)`', r'<code>\1</code>', text)
    def link(match):
        label, target = match.groups()
        if target.startswith(('javascript:', 'data:', '//')):
            raise ValueError('Unsupported link scheme')
        if not target.startswith(('https:', 'http:', '#', 'mailto:')):
            path, marker, anchor = target.partition('#')
            docs = str(ROOT / 'docs')
            path = posixpath.relpath(posixpath.normpath(posixpath.join(docs, base, path)), docs)
            mapped = {source: output for source, output, _ in PAGES}
            mapped["what-is-aida.md"] = "../what-is-aida.html"
            target = mapped.get(path, '../' + path) + (marker + anchor if marker else '')
        return f'<a href="{target}">{label}</a>'
    text = re.sub(r'\[([^\]]+)\]\(([^\s)]+)\)', link, text)
    text = re.sub(r'\*\*([^*]+)\*\*', r'<strong>\1</strong>', text)
    return text


def graphic_description(graphic_path, fallback):
    """Alt text for an SVG asset: its <title> and <desc>, else the fallback."""
    svg = ET.fromstring(graphic_path.read_text())
    # trace:TASK-HOME-128 | ai:codex
    description = '. '.join(' '.join(node.itertext()).strip().rstrip('.')
                           for tag in ('title', 'desc')
                           for node in svg.findall('{http://www.w3.org/2000/svg}' + tag))
    return description + '.' if description else fallback


def figure(graphic_path, fallback):
    description = graphic_description(graphic_path, fallback)
    return f'<figure><img class="guide-graphic" src="assets/{graphic_path.name}" alt="{html.escape(description, quote=True)}"></figure>'


# trace:TASK-B6B1278890774EF993D2EBC327862470-277 | ai:claude
# A line holding only `![label](showcase/assets/<name>.svg)` places that
# diagram in the page body. The path is relative to docs/, so the Markdown
# source also renders the image when read on the forge.
FIGURE = re.compile(r'^!\[([^\]]+)\]\(([^)]+\.svg)\)$')


# trace:STORY-2839 | ai:claude
# GFM pipe tables: a `| a | b |` header line directly followed by a
# `| --- | :-: |` separator with the same cell count. `\|` is a literal pipe
# inside a cell; cell text goes through inline(), which HTML-escapes it.
TABLE_PIPE = re.compile(r'(?<!\\)\|')


def is_table_row(line):
    stripped = line.strip()
    return len(stripped) > 1 and stripped.startswith('|') and stripped.endswith('|') and not stripped.endswith('\\|')


def parse_table_row(line):
    return [cell.strip().replace('\\|', '|') for cell in TABLE_PIPE.split(line.strip()[1:-1])]


def is_table_separator(line, width):
    if not is_table_row(line):
        return False
    cells = parse_table_row(line)
    return len(cells) == width and all(re.fullmatch(r':?-+:?', cell) for cell in cells)


# trace:STORY-2839 | ai:claude
# The renderer has no nested lists and no single-asterisk emphasis, so either
# would publish literal "  - " or "*text*". Refuse the source instead, naming
# file:line, rather than render it wrong.
NESTED_ITEM = re.compile(r'^\s+(?:[-*+]|\d+[.)])\s')
STRAY_ASTERISK = re.compile(r'\*(?=\S)|(?<=\S)\*')


def refuse_unrendered(source, name):
    code = False
    for number, line in enumerate(source.splitlines(), 1):
        if line.startswith('```'):
            code = not code
        if code or line.startswith(('```', '<!--')):
            continue
        if NESTED_ITEM.match(line):
            raise ValueError(f'{name}:{number}: nested list items are not rendered; flatten the list')
        text = re.sub(r'`[^`]+`', '', re.sub(r'^[-*] ', '', line))
        if STRAY_ASTERISK.search(re.sub(r'\*\*[^*]+\*\*', '', text)):
            raise ValueError(f'{name}:{number}: single-asterisk emphasis is not rendered; use **bold** or plain text')


def render(source, base='.'):
    output, paragraph, listing, table, code, slugs = [], [], None, None, None, set()
    def flush():
        if paragraph:
            output.append('<p>' + inline(' '.join(paragraph), base) + '</p>')
            paragraph.clear()
    def close_list():
        nonlocal listing
        if listing:
            output.append(f'</{listing}>')
            listing = None
    def close_table():
        nonlocal table
        if table:
            headers, rows = table
            cells = lambda row, tag: ''.join(f'<{tag}>{inline(cell, base)}</{tag}>' for cell in (row + [''] * len(headers))[:len(headers)])
            body = ''.join('<tr>' + cells(row, 'td') + '</tr>' for row in rows)
            output.append('<div class="table-wrap"><table><thead><tr>' + cells(headers, 'th') + '</tr></thead><tbody>' + body + '</tbody></table></div>')
            table = None
    lines, skip = source.splitlines(), False
    for i, line in enumerate(lines):
        if skip:
            skip = False; continue
        if line.startswith('```'):
            flush(); close_list(); close_table()
            if code is None:
                code = []
            else:
                output.append('<pre><code>' + html.escape('\n'.join(code)) + '</code></pre>')
                code = None
            continue
        if code is not None:
            code.append(line); continue
        if line.startswith('<!--'):
            continue
        if table is not None and is_table_row(line):
            table[1].append(parse_table_row(line)); continue
        close_table()
        if is_table_row(line) and i + 1 < len(lines) and is_table_separator(lines[i + 1], len(parse_table_row(line))):
            flush(); close_list()
            table, skip = (parse_table_row(line), []), True
            continue
        image = FIGURE.match(line)
        if image:
            flush(); close_list()
            # trace:STORY-1651 | ai:codex — moved guides resolve figures from their source directory.
            graphic_path = (ROOT / 'docs' / base / image[2]).resolve()
            if graphic_path.parent != (SITE / 'assets').resolve() or not re.fullmatch(r'[a-z0-9-]+\.svg', graphic_path.name):
                raise ValueError('Figures must name showcase/assets/<name>.svg: ' + image[2])
            if not graphic_path.is_file():
                raise ValueError('Missing figure asset: ' + image[2])
            output.append(figure(graphic_path, image[1]))
            continue
        if line.startswith('!['):
            raise ValueError('Figures must be a whole line naming showcase/assets/<name>.svg: ' + line)
        heading = re.match(r'^(#{1,6}) (.+)$', line)
        item = re.match(r'^[-*] (.+)$', line)
        if not line.strip() or heading or item or line.startswith('> '):
            flush()
        if item:
            if listing is None:
                listing = 'ul'; output.append('<ul>')
            output.append('<li>' + inline(item[1], base) + '</li>'); continue
        close_list()
        if heading:
            level, title = len(heading[1]), heading[2]
            anchor = slug(title)
            if anchor in slugs:
                raise ValueError('Duplicate heading: ' + title)
            slugs.add(anchor)
            output.append(f'<h{level} id="{anchor}">{inline(title, base)}</h{level}>')
        elif line.startswith('> '):
            output.append('<blockquote><p>' + inline(line[2:], base) + '</p></blockquote>')
        elif line.strip():
            paragraph.append(line)
    flush(); close_list(); close_table()
    if code is not None:
        raise ValueError('Unclosed code fence')
    return '\n'.join(output)


def search_text(content):
    text = re.sub(r'<!--.*?-->', '', content, flags=re.S)
    text = re.sub(r'^!\[([^\]]+)\]\([^\s)]+\)$', r'\1', text, flags=re.M)
    text = re.sub(r'\[([^\]]+)\]\([^\s)]+\)', r'\1', text)
    text = re.sub(r'^#{1,6} ', '', text, flags=re.M)
    text = re.sub(r'^> ?', '', text, flags=re.M)
    # trace:STORY-2839 | ai:claude — table separators and pipes are layout, not text.
    def table_text(line):
        if not is_table_row(line):
            return line
        cells = parse_table_row(line)
        return '' if all(re.fullmatch(r':?-+:?', cell) for cell in cells) else ' '.join(cells)
    text = '\n'.join(table_text(line) for line in text.splitlines())
    text = text.replace('`', '').replace('**', '')
    return re.sub(r'\s+', ' ', text).strip()


# trace:STORY-2219 | ai:claude
def glossary_terms(content, output, source, category):
    """One search record per `###` entry under the glossary's `## Terms` heading."""
    terms, title, body, in_terms = [], None, [], False
    def close():
        if title is not None:
            section = '### ' + title + '\n' + '\n'.join(body)
            terms.append({'category': category, 'kind': 'term', 'title': title, 'url': output + '#' + slug(title), 'source': '../' + source, 'text': search_text('\n'.join(body)), 'sha256': hashlib.sha256(section.encode()).hexdigest()})
    for line in content.splitlines():
        if line.startswith('## '):
            close(); title, body = None, []
            in_terms = line == '## Terms'
        elif in_terms and line.startswith('### '):
            close(); title, body = line[4:], []
        elif title is not None:
            body.append(line)
    close()
    if not terms:
        raise ValueError('Glossary has no ### entries under ## Terms: ' + source)
    return terms


def render_outputs():
    """Collect all derived content before checking or writing any output."""
    outputs = {}
    seen = {"library.html", "index.html"}
    template = (SITE / 'page-template.html').read_text()
    entries, terms = [], []
    for (source, output, title), metadata in zip(PAGES, MANIFEST['pages']):
        if Path(output).name != output or not output.endswith('.html'):
            raise ValueError('Output must be an HTML basename')
        if output in seen:
            raise ValueError('Duplicate or reserved output: ' + output)
        seen.add(output)
        if metadata['category'] not in ('human', 'operator'):
            raise ValueError('Unknown audience category')
        source_path = ROOT / 'docs' / source
        resolved = source_path.resolve()
        is_glossary = bool(metadata.get('glossary'))
        allowed = GLOSSARY_SOURCE_DIR if is_glossary else ROOT / 'docs'
        if is_glossary and resolved.parent != allowed.resolve():
            raise ValueError('A glossary source must be in ' + str(allowed.relative_to(ROOT)))
        resolved.relative_to(allowed.resolve())
        if source_path.suffix != '.md' or source_path.is_symlink():
            raise ValueError('Only ordinary Markdown sources may be selected')
        subprocess.run(['git', 'ls-files', '--error-unmatch', '--', str(resolved.relative_to(ROOT.resolve()))], cwd=ROOT, check=True, stdout=subprocess.DEVNULL)
        content = source_path.read_text()
        refuse_unrendered(content, str(resolved.relative_to(ROOT.resolve())))
        entries.append({'title': content.splitlines()[0].removeprefix('# '), 'url': output, 'source': '../' + source, 'category': metadata['category'], 'text': search_text(content), 'sha256': hashlib.sha256(content.encode()).hexdigest()})
        if is_glossary:
            terms.extend(glossary_terms(content, output, source, metadata['category']))
        nav = build_nav(output)
        graphic_path = SITE / 'assets' / (Path(output).stem + '.svg')
        graphic = ''
        if graphic_path.exists():
            graphic = figure(graphic_path, title)
        interactive = ''
        scripts = ''
        # trace:TASK-B6B1278890774EF993D2EBC327862470-109 | ai:codex
        if output == 'autonomy.html':
            landing = (SITE / 'index.html').read_text()
            interactive = re.search(r'<section class="autonomy shell" id="autonomy">.*?</section>', landing, re.S).group(0)
        # trace:TASK-B6B1278890774EF993D2EBC327862470-113 | ai:codex
        heading, separator, body = render(content, posixpath.dirname(source) or '.').partition('</h1>')
        if not separator or not heading.startswith('<h1 '):
            raise ValueError('Guide must start with a level-one heading: ' + source)
        page = template.replace('{{interactive}}', interactive).replace('{{scripts}}', scripts).replace('{{heading}}', heading + separator).replace('{{graphic}}', graphic).replace('{{provenance}}', 'the source guide').replace('{{title}}', html.escape(title)).replace('{{nav}}', nav).replace('{{source}}', '../' + source).replace('{{content}}', body)
        outputs[SITE / output] = page
    outputs.update(render_library(template, entries, terms))
    return outputs


def render_library(template, entries, terms=()):
    # Only manifest-selected tracked source text enters this content index.
    cards = []
    for entry in entries:
        cards.append(f'<article class="library-card" data-url="{entry["url"]}" data-category="{entry["category"]}"><p class="eyebrow">{entry["category"]} guide</p><h2><a href="{entry["url"]}">{html.escape(entry["title"])}</a></h2><p class="excerpt">{html.escape(entry["text"][:180])}…</p><a href="{entry["source"]}">Source Markdown</a></article>')
    # trace:STORY-2219 | ai:claude
    # Glossary terms are searchable but stay hidden until a search matches them.
    for term in terms:
        cards.append(f'<article class="library-card term-card" data-url="{term["url"]}" data-category="{term["category"]}" data-term hidden><p class="eyebrow">glossary term</p><h2><a href="{term["url"]}">{html.escape(term["title"])}</a></h2><p class="excerpt">{html.escape(term["text"][:180])}…</p></article>')
    entries = list(entries) + list(terms)
    content = (SITE / 'library-template.html').read_text().replace('{{cards}}', '\n'.join(cards))
    nav = build_nav('library.html')
    scripts = '<script src="search-data.js" defer></script><script src="library.js" defer></script>'
    page = template.replace('{{heading}}', '').replace('{{title}}', 'Documentation library').replace('{{nav}}', nav).replace('{{source}}', 'publication.json').replace('{{content}}', content).replace('{{graphic}}', '').replace('{{interactive}}', '').replace('{{scripts}}', scripts)
    page = page.replace('{{provenance}}', 'the publication manifest')
    data = json.dumps(entries, ensure_ascii=True, sort_keys=True, indent=2).replace('<', '\\u003c')
    return {SITE / 'library.html': page, SITE / 'search-data.js': ('// Generated by build.py; do not edit.\n// trace:TASK-B6B1278890774EF993D2EBC327862470-111 | ai:codex\nwindow.AIDA_DOCS = ' + data + ';\n')}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true', help='Report generated-file drift without writing files')
    args = parser.parse_args(argv)
    outputs = render_outputs()
    if args.check:
        # Check tracked publication artifacts; no generated writes occur in this mode.
        paths = [str(path.relative_to(ROOT)) for path in outputs]
        subprocess.run(['git', 'ls-files', '--error-unmatch', '--', *paths], cwd=ROOT, check=True, stdout=subprocess.DEVNULL)
        drifted = [path for path, content in outputs.items()
                   if not path.is_file() or path.read_bytes() != content.encode('utf-8')]
        for path in drifted:
            print('Generated output drift: ' + str(path.relative_to(ROOT)), file=sys.stderr)
        return int(bool(drifted))
    for path, content in outputs.items():
        path.write_text(content, encoding='utf-8')
    return 0


if __name__ == '__main__':
    sys.exit(main())
