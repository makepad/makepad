"""Build the editable SVG application-icon families; stdlib only.

Run from any directory with `python3 widgets/themes/build_icons.py`.
The resulting SVGs are embedded by app_icon.rs and hotload from a checkout.
"""
from pathlib import Path
import math

ROOT = Path(__file__).parent
FILE_ICONS = ROOT.parent.parent / 'apps/apps/files/resources/icons'
COLORS = {
    'applications': '#737eae', 'browser': '#168df5', 'files': '#00b9f1',
    'terminal': '#252b34', 'mixer': '#f05a83', 'task': '#35bb86',
    'sheets': '#24a366', 'photos': '#f083b4', 'fabric': '#539ade',
    'score': '#ef7b39', 'video': '#8c5cdd', 'route': '#65b876',
    'vj': '#c159d5', 'studio': '#526fdf', 'scope': '#159baf',
    'image': '#699fe3', 'pdf': '#e9515a', 'aichat': '#28a899',
    'counter': '#f2725c', 'app': '#7589bf',
}

def path(d, fill='none', stroke='#ffffff', width=3, cap='round'):
    return f'<path d="{d}" fill="{fill}" stroke="{stroke}" stroke-width="{width}" stroke-linecap="{cap}" stroke-linejoin="round"/>'

def rect(x,y,w,h,fill,rx=0,stroke='none',sw=1):
    return f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{rx}" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>'

def circle(x,y,r,fill,stroke='none',sw=1):
    return f'<circle cx="{x}" cy="{y}" r="{r}" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>'

def tint(color, amount):
    channels = [int(color[i:i+2], 16) for i in (1, 3, 5)]
    target = 255 if amount > 0 else 0
    return '#' + ''.join(f'{round(c + (target-c)*abs(amount)):02x}' for c in channels)

MAC_SHADOW = '<g opacity="0.12">' + rect(3,4.5,58,57,'#101521',13) + '</g>'

def mac_tile(fill):
    # Soft contact shadow and an inset highlight, both intentionally restrained
    # so the dock's glass supplies the surrounding depth.
    return MAC_SHADOW + rect(3,3,58,57,fill,13)

def mac_glint():
    # A broad surface reflection, without a hairline around the silhouette.
    return rect(3.5,3.5,57,56,'url(#shine)',12.5)

# The two ends of the tile gradient. Foregrounds keep their own material
# colors on Windows, where most of the artwork stands on its own.
PALETTES = {
    'write': ('#409dff','#1645bc'), 'sandbox': ('#50489e','#211945'),
    'stage': ('#d244db','#5817a2'), 'synth': ('#ff9850','#cd351b'),
    'town': ('#25cbb0','#026962'), 'msh': ('#34445c','#10141f'),
    'dso': ('#177088','#082331'), 'looper': ('#16cfef','#0560cb'),
    'flow': ('#8173ff','#3425b9'), 'story': ('#ff5b73','#b3073e'),
    'party': ('#ff9132','#df1979'), 'aihub': ('#4637cb','#04abc7'),
    'xrbridge': ('#435778','#121928'), 'devhub': ('#448bf5','#102e56'),
    'desklink': ('#02babe','#02499d'), 'arch-installer': ('#22c7ad','#026967'),
    'agent_vm': ('#485e79','#19263b'), 'splash': ('#24dcf0','#0655c9'),
    'box3d': ('#a97bff','#571dc2'), 'storybook': ('#f35492','#8f0f59'),
    'fab': ('#ffb543','#d84904'), 'calculator': ('#44444c','#18181f'),
    'settings': ('#a2acbc','#475263'),
}
INK = '#d5dce8'
WHITE = '#ffffff'

def svg(body, size=64):
    return (f'<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" '
            f'viewBox="0 0 {size} {size}">{body}</svg>\n')

def gradient(name, top, bottom):
    return (f'<linearGradient id="{name}" x2="0" y2="1"><stop stop-color="{top}"/>'
            f'<stop offset="1" stop-color="{bottom}"/></linearGradient>')

SHINE = ('<linearGradient id="shine" x2="0" y2="1">'
         '<stop stop-color="#ffffff" stop-opacity="0.12"/>'
         '<stop offset="0.65" stop-color="#ffffff" stop-opacity="0"/></linearGradient>')

def date_slot(name, x, y, w, h, ink):
    # A box app_icon.rs fills with today's text: the cap height and the
    # widest the text may run, in the slot's fill. The rect paints nothing.
    return f'<rect id="{name}" x="{x:g}" y="{y:g}" width="{w:g}" height="{h:g}" fill="{ink}" fill-opacity="0"/>'

def calendar(style):
    # The header carries today's weekday and the page today's day of the
    # month, drawn live into the two date slots; the page centers its slot.
    if style == 'windows-2000':
        return svg(rect(2,0,12,16,'#000000')+rect(3,1,10,3,'#e00000')
                   +rect(3,1,10,1,'#ff8080')
                   +'<path id="page" fill="#ffffff" d="M3 4 H13 V15 H3 Z"/>'
                   +date_slot('weekday',3.5,2,9,2,WHITE)+date_slot('day',4,6,8,7,'#000080'),16)
    if style == 'omarchy':
        # The rings leave no room for a weekday in the outline header.
        frame = path('M14 22 V11 H50 V22',stroke=INK,width=2.6,cap='butt')
        frame += rect(21.7,6,2.6,10,INK,1.3)+rect(39.7,6,2.6,10,INK,1.3)
        page = '<path id="page" d="M14 22 H50 V54 H14 Z" fill="none" stroke="#d5dce8" stroke-width="2.6" stroke-linejoin="round"/>'
        return svg(frame+page+date_slot('day',18,28,28,20,INK))
    else:
        left, start, top, bottom, corner, numeral = {
            'macos': (3,3,21,60,13,24),
            'ios': (1,1,21,63,15,24),
            'windows': (5,5,20,59,9,23),
            'android': (11,10,25,54,6,19.5),
        }[style]
        right = 64-left
        a, b = left+corner, right-corner
        y, z = start+corner, bottom-corner
        frame = '<defs>'+gradient('red','#ff5245','#d62521')+(SHINE if style=='macos' else '')+'</defs>'
        if style=='macos':
            frame += MAC_SHADOW
        elif style=='android':
            frame += circle(32,32,31,'#dee6f3')
        frame += path(f'M{a} {start} H{b} Q{right} {start} {right} {y} V{top} H{left} V{y} Q{left} {start} {a} {start} Z','url(#red)','none')
        # The weekday's caps, centered in the header with room for WED.
        frame += date_slot('weekday',17,(top+start)/2-3.8,30,7.6,WHITE)
        page = (f'<path id="page" fill="#ffffff" d="M{left} {top} H{right} V{z} '
                f'Q{right} {bottom} {b} {bottom} H{a} Q{left} {bottom} {left} {z} Z"/>')
        page += f'<g opacity="0.08">{rect(left,top,right-left,1,"#000000")}</g>'
        page += date_slot('day',left+5,(top+bottom-numeral)/2,right-left-10,numeral,'#1d1d1f')
    return svg(frame+page+(mac_glint() if style=='macos' else ''))

def gear(outline):
    points = []
    for tooth in range(8):
        for offset, r in [(-14,16),(-8,21),(8,21),(14,16)]:
            angle = math.radians(tooth*45+offset)
            points.append(f'{32+r*math.cos(angle):.2f} {32+r*math.sin(angle):.2f}')
    rim = 'M'+' L'.join(points)+' Z'
    if outline:
        return path(rim,stroke=INK,width=2.6)+circle(32,32,7,'none',INK,2.6)
    return (path(rim,'#edf2fa',WHITE,1)+circle(32,32,12,'#637084')
            +circle(32,32,9,'#c7d2e0',WHITE,1.2)+circle(32,32,6,'#354152'))

def keycaps(outline):
    light, dark = '#edf0f7', '#21212a'
    keys = [(12,12,light,'M16 21 H26 M21 16 V26'),
            (34,12,'#ffa526','M38 21 H48'),
            (12,34,light,'M17 39 L25 47 M25 39 L17 47'),
            (34,34,'#ffa526','M38 40.5 H48 M38 45.5 H48')]
    return ''.join((rect(x,y,18,18,'none',4,INK,2.4) if outline else rect(x,y,18,18,c,4))
                   +path(glyph,stroke=INK if outline else dark,width=2.4,cap='butt')
                   for x,y,c,glyph in keys)

# Outline variants use open contours and negative space instead of tinting
# overlapping opaque layers the same color.
OUTLINES = {
    'camera': 'M9 20 H22 L26 13 H38 L42 20 H55 V50 H9 Z M32 24 A10 10 0 1 1 32 44 '
              'A10 10 0 1 1 32 24 Z M46 26 H49',
    'clock': 'M32 9 A23 23 0 1 1 32 55 A23 23 0 1 1 32 9 Z M32 17 V32 L43 38',
    'weather': 'M16 33 A11 11 0 1 1 34 22 M23 7 V11 M8 13 L11 16 M39 12 L36 15 M5 25 H9 '
               'M21 51 A9 9 0 1 1 23 33 C27 21 46 21 48 35 A8 8 0 0 1 48 51 Z',
    'finance': 'M29 52 H12 V10 H45 V25 M20 20 H37 M20 28 H30 M20 36 H25 '
               'M43 31 A12 12 0 1 0 43 55 A12 12 0 1 0 43 31 Z M43 38 V48 M38 43 H48',
    'translator': 'M21 44 H10 V12 H54 V44 H36 L21 54 Z M16 20 H32 M24 16 V20 '
                  'M29 20 Q27 31 16 35 M19 24 Q22 31 30 35 M35 36 L42 19 L49 36 M38 30 H46',
    'fab': 'M32 8 L53 20 V44 L32 56 L11 44 V20 Z M11 20 L32 32 L53 20 M32 32 V56 '
           'M24 20 L32 15 L40 20 L32 25 Z M40 43 V36 L46 33',
    'write': 'M31 53 H12 V10 H43 V21 M20 20 H34 M20 28 H28 M20 36 H24 '
             'M29 51 L33 40 L49 24 L56 31 L40 47 Z M44 29 L51 36',
    'sandbox': 'M8 33 L20 26 L32 33 V47 L20 54 L8 47 Z M8 33 L20 40 L32 33 M20 40 V54 '
               'M32 47 L44 40 V26 L32 19 L20 26 M32 33 L44 26 M40 12 L47 8 L54 12 V20 L47 24 L40 20 Z',
    'stage': 'M8 16 L15 9 L25 18 L18 25 Z M39 18 L49 9 L56 16 L46 25 Z '
             'M22 22 L44 39 M42 22 L20 39 M10 49 H20 L24 42 L30 55 L35 44 L39 49 H54',
    'synth': 'M9 13 H55 V51 H9 Z M9 32 H55 M20 32 V51 M32 32 V51 M44 32 V51 '
             'M15 23 Q19 13 23 23 Q27 33 31 23 M39 21 V24 M47 21 V24',
    'town': 'M8 35 L20 24 L32 35 L45 21 L57 35 M12 32 V51 H53 V32 M32 35 V51 '
            'M19 51 V40 H25 V51 M41 36 H45 V40 H41 Z M17 17 Q30 5 44 14',
    'msh': 'M32 8 L53 20 V44 L32 56 L11 44 V20 Z M21 25 L28 32 L21 39 M33 39 H43 M40 19 V27 M36 23 H44',
    'dso': 'M8 13 H56 V51 H8 Z M13 25 C22 5 27 45 37 25 Q42 15 50 25 M14 43 H21 V34 H32 V43 H43 V34 H50',
    'looper': 'M48 17 A22 22 0 1 0 54 32 M48 8 V18 H38 '
              'M32 32 C14 9 14 55 32 32 C50 9 50 55 32 32 Z',
    'flow': 'M8 12 H21 V24 H8 Z M8 40 H21 V52 H8 Z M43 26 H56 V38 H43 Z '
            'M21 18 C35 18 27 32 43 32 M21 46 C35 46 27 32 43 32',
    'story': 'M15 26 L32 9 L49 26 L32 43 Z M22 11 L7 26 L22 41 M42 11 L57 26 L42 41 '
             'M10 50 H54 M32 46 V55',
    'party': 'M9 55 L19 24 L40 45 Z M15 36 L28 49 M28 23 Q37 18 31 9 M41 35 Q49 29 55 36 '
             'M37 27 L44 20 M49 8 V20 M43 14 H55 M12 15 L16 18 M47 49 L50 54',
    'aihub': 'M32 20 L43 26 V38 L32 44 L21 38 V26 Z M32 20 V10 M32 44 V54 '
             'M21 26 L12 21 M21 38 L12 43 M43 26 L52 21 M43 38 L52 43',
    'xrbridge': 'M9 24 Q10 17 20 17 H44 Q54 17 55 24 L56 38 Q56 47 46 47 H42 '
                'C37 47 37 40 32 40 C27 40 27 47 22 47 H18 Q8 47 8 38 Z M16 27 Q20 23 27 24 M39 24 H45',
    'devhub': 'M9 11 H40 V22 H9 Z M9 30 H30 V41 H9 Z M16 16.5 H20 M16 35.5 H20 '
              'M25 22 V30 M25 41 V48 H33 M44 30 A12 12 0 1 1 44 54 A12 12 0 1 1 44 30 M38 42 L42 46 L50 38',
    'desklink': 'M34 31 H8 V10 H40 V22 M30 33 H56 V54 H24 V42 M40 31 L48 23 L40 15 M48 23 H33 '
                'M24 33 L16 41 L24 49 M16 41 H31',
    'arch-installer': 'M32 9 V38 M20 26 L32 38 L44 26 M16 31 L9 43 V53 H55 V43 L48 31 M9 43 H55 M44 48 H48',
    'agent_vm': 'M32 8 L52 16 V31 Q52 46 32 56 Q12 46 12 31 V16 Z M23 25 L29 31 L23 37 M34 37 H42',
    'splash': 'M32 7 C28 15 17 26 17 35 A15 15 0 0 0 47 35 C47 26 36 15 32 7 Z '
              'M24 35 Q24 41 30 43 M11 44 C0 60 64 60 53 44',
    'box3d': 'M11 16 L43 10 L54 20 V47 L22 54 L11 43 Z M11 16 L22 27 L54 20 M22 27 V54 '
             'M29 33 L47 29 V41 L29 45 Z',
    'storybook': 'M32 19 Q22 11 8 14 V47 Q22 44 32 52 Q42 44 56 47 V14 Q42 11 32 19 V52 '
                 'M15 24 H24 M15 32 H21 M40 25 H49 V34 H40 Z',
}

def mono_symbol(name):
    if name == 'settings': return gear(True)
    if name == 'calculator': return keycaps(True)
    art = path(OUTLINES[name],stroke=INK,width=2.8)
    if name == 'aihub':
        art += ''.join(circle(x,y,3.8,INK) for x,y in SYNAPSES)
    return art

SYNAPSES = [(32,10),(52,21),(52,43),(32,54),(12,43),(12,21)]

def cube(x, y, r, top, left, right):
    h = r*.55
    return (path(f'M{x-r} {y:g} L{x} {y-h:g} L{x+r} {y:g} V{y+r:g} L{x} {y+r+h:g} L{x-r} {y+r:g} Z',left,'none')
            +path(f'M{x} {y+h:g} L{x+r} {y:g} V{y+r:g} L{x} {y+r+h:g} Z',right,'none')
            +path(f'M{x-r} {y:g} L{x} {y-h:g} L{x+r} {y:g} L{x} {y+h:g} Z',top,'none'))

def symbol(name):
    if name == 'settings': return gear(False)
    if name == 'calculator': return keycaps(False)
    if name == 'fab':
        return (cube(32,21,21,'#fff1c2','#ffa124','#c44b0c')
                +path('M32 9.5 L53 21 V42 L32 53.5 L11 42 V21 Z M11 21 L32 32.5 L53 21 M32 32.5 V53.5',stroke='#fff7da',width=1.8)
                +path('M22 21 L32 15.5 L42 21 L32 26.5 Z','#c95a12','none')
                +path('M22 21 L32 21 V15.5 L42 21 L32 26.5 Z','#ffac30','none')
                +path('M39 45 V37 L46 33 V28 M18 29 V36 L25 40',stroke='#fff6d2',width=2)
                +circle(39,44,2.4,WHITE)+circle(25,40,2.4,WHITE))
    if name == 'write':
        return (rect(13,10,33,44,'#1743a7',4)
                +rect(13,9,33,43,'#fffef4',4)
                +rect(19,16,14,4,'#2362c5',1)
                +path('M20 26 H39 M20 32 H33 M20 38 H27',stroke='#80a4d5',width=2.3)
                +path('M29 52 L33 36 L46 30 L52 36 L45 49 Z','#ffca46','#ab590c',1.5)
                +path('M29 52 L39 42',stroke='#904111',width=2)+circle(39,42,2.5,'#904111')
                +path('M43 31 L51 23 L59 31 L51 39 Z','#163572','none')
                +path('M43 32 L50 39',stroke='#ffdb74',width=3))
    if name == 'sandbox':
        return (cube(22,33,12,'#9bffba','#31d787','#07815f')
                +cube(43,31,10,'#fff3a7','#ffbf3e','#ed681a')
                +cube(32,14,9,'#b1f5ff','#59ceff','#2771df')
                +cube(49,12,4,'#ffffff','#d2abff','#9362fe'))
    if name == 'stage':
        return (path('M13 18 L21 12 L54 43 H36 Z','#ff8adc','none')
                +path('M51 18 L43 12 L10 43 H28 Z','#58eaff','none')
                +path('M32 22 L37.5 27 L32 34 L26.5 27 Z','#ffedfc','none')
                +path('M10 17 L17 10 L26 18 L18 26 Z M38 18 L47 10 L54 17 L46 26 Z',WHITE,'none')
                +rect(10,44,44,7,'#491471',3.5)
                +path('M14 47 H21 L24 42 L28 52 L33 39 L37 50 L40 45 L43 47 H50',width=2.4))
    if name == 'synth':
        return (rect(9,13,46,38,'#301d29',5)+rect(13,17,20,11,'#753528',2)
                +path('M16 23 Q19 15 23 23 Q27 31 30 22',stroke='#ffdf73',width=2)
                +circle(39,22,4,'#ffb647')+circle(49,22,4,'#f67047')
                +path('M39 22 V19 M49 22 L51 20',stroke='#532026',width=1.6)
                +''.join(rect(x,32,8,15,WHITE,1) for x in (13,23,33,43))
                +''.join(rect(x,31,5,10,'#301d29',1) for x in (19.5,29.5,39.5)))
    if name == 'town':
        return (path('M16 23 Q31 4 48 20',stroke='#b8ffdf',width=2)
                +circle(16,23,3,'#ffde72')+circle(48,20,3,'#ffde72')+circle(31,13,3,WHITE)
                +path('M27 50 V33 L41 21 L54 33 V50 Z','#9be4ce','none')
                +path('M27 34 L41 21 L54 33',stroke='#124c5f',width=4)
                +rect(39,33,7,7,'#fff799',1)
                +path('M11 50 V37 L24 25 L37 37 V50 Z','#fff7db','none')
                +path('M9 38 L24 25 L39 38',stroke='#ff8048',width=5)
                +rect(21,39,7,11,'#116670',2)+rect(10,49,44,3,'#084f59',1.5))
    if name == 'msh':
        return (path('M32 9 L52 20 V44 L32 55 L12 44 V20 Z','#122031','#61e8c3',2.6)
                +path('M22 25 L29 32 L22 39 M34 39 H43',width=3.4)
                +path('M41 15 L44 21 L50 24 L44 27 L41 33 L38 27 L32 24 L38 21 Z','#38d9a9','none'))
    if name == 'dso':
        return (rect(8,13,48,38,'#09232f',5,'#77c1c6',2)
                +path('M20 15 V49 M32 15 V49 M44 15 V49 M10 25 H54 M10 38 H54',stroke='#285664',width=1.2)
                +path('M13 26 C20 7 28 45 36 26 Q43 10 51 26',stroke='#ffe55e',width=2.6)
                +path('M13 42 H21 V34 H32 V42 H43 V34 H51',stroke='#55f6ff',width=2.6))
    if name == 'looper':
        return (circle(32,32,22,'#096ecb','#84ebff',2.5)
                +path('M11 32 A21 21 0 0 1 48 18 M47 10 L48 19 L39 18',width=3.4)
                +path('M32 32 C12 7 12 57 32 32 C52 7 52 57 32 32 Z',width=3.5)
                +path('M32 11 V15 M32 49 V53 M11 32 H15 M49 32 H53',stroke='#79faff',width=2.5))
    if name == 'flow':
        return (path('M17 18 C37 18 25 32 46 32 M17 46 C37 46 25 32 46 32',stroke='#ccc9ff',width=4)
                +rect(9,10,17,16,'#7dffeb',5)+rect(9,38,17,16,'#ffd174',5)
                +rect(38,23,17,18,WHITE,5)
                +''.join(circle(x,y,2.8,'#372798') for x,y in [(19,18),(19,46),(45,32)]))
    if name == 'story':
        return (path('M8 27 L22 13 L36 27 L22 41 Z','#ffb04a','none')
                +path('M28 27 L42 13 L56 27 L42 41 Z','#ffa1b4','none')
                +path('M14 27 L32 9 L50 27 L32 45 Z',WHITE,'none')
                +path('M26 27 L32 21 L38 27 L32 33 Z','#dc1749','none')
                +path('M12 50 H52 M32 44 V54',width=3)+circle(32,50,3,'#ffd172'))
    if name == 'party':
        return (path('M10 54 L19 23 L41 45 Z','#ffde62',WHITE,1.8)
                +path('M16 35 L29 48 L22 50 L14 42 Z','#e73965','none')
                +path('M22 25 Q37 26 39 42 Q26 42 22 25 Z','#8f2169','none')
                +path('M28 29 Q36 17 29 11 M36 35 Q45 27 54 33',width=3)
                +path('M46 8 L49 15 L56 18 L49 21 L46 28 L43 21 L36 18 L43 15 Z','#fff295','none')
                +circle(16,15,3,'#97fff5')+circle(50,45,3,'#97fff5'))
    if name == 'aihub':
        return (path('M32 10 V54 M12 21 L52 43 M12 43 L52 21',stroke='#a2fffe',width=3)
                +''.join(circle(x,y,4.2,WHITE) for x,y in SYNAPSES)
                +path('M32 19 L43 25.5 V38.5 L32 45 L21 38.5 V25.5 Z','#20268b',WHITE,2.4)
                +path('M32 24 L34.5 29.5 L40 32 L34.5 34.5 L32 40 L29.5 34.5 L24 32 L29.5 29.5 Z','#7dfafa','none'))
    if name == 'xrbridge':
        return (path('M9 24 Q10 16 21 16 H43 Q54 16 55 24 L56 38 Q56 47 46 47 H42 '
                     'C37 47 37 40 32 40 C27 40 27 47 22 47 H18 Q8 47 8 38 Z','#e0e9fa','#8196bc',1.2)
                +path('M12 29 Q12 22 20 22 H44 Q52 22 52 29 V36 Q52 43 44 43 '
                      'C39 43 39 36 32 36 C25 36 25 43 20 43 Q12 43 12 36 Z','#181b42','none')
                +path('M17 33 Q17 27 26 27',stroke='#62eeff',width=3.5)
                +path('M38 27 Q47 27 47 33',stroke='#df8bff',width=3.5))
    if name == 'devhub':
        return (path('M16 17 V48 H41',stroke='#74d6ff',width=3)
                +''.join(rect(10,y,34,13,WHITE,3)+circle(17,y+6.5,2.6,'#12568c')
                         +rect(24,y+5,13,3,'#77c3f4',1.5) for y in (10,27))
                +circle(43,42,12,'#09a76b','#b0ffdd',2)
                +path('M37 42 L41 46 L49 37',width=3.5))
    if name == 'desklink':
        return (rect(8,12,35,25,'#173773',4,'#a4efff',3)
                +rect(21,27,35,25,'#116ab0',4,WHITE,3)
                +path('M16 20 H32 M28 16 L32 20 L28 24 M48 42 H32 M36 38 L32 42 L36 46',stroke='#75fff1',width=2.8))
    if name == 'arch-installer':
        return (path('M9 42 L16 29 H48 L55 42 V50 H9 Z','#77daca','none')
                +rect(9,40,46,13,'#103e58',3)+rect(16,45,13,3,'#c7e9ef',1.5)
                +circle(47,46.5,2.5,'#66ffad')
                +path('M27 9 H37 V24 H46 L32 38 L18 24 H27 Z',WHITE,'#008779',1.6))
    if name == 'agent_vm':
        return (path('M32 8 L52 16 V31 Q52 46 32 56 Q12 46 12 31 V16 Z','#192538','#ffcc64',3)
                +cube(32,24,12,'#ffe091','#ffb43c','#ed7717')
                +path('M23 29 L28 34 L23 36 M36 37 L41 34',stroke='#403120',width=2.2))
    if name == 'splash':
        return (path('M14 43 C-2 59 66 59 50 43',stroke='#7cfcff',width=3)
                +path('M32 7 C28 15 17 26 17 35 A15 15 0 0 0 47 35 C47 26 36 15 32 7 Z',WHITE,'none')
                +path('M23 34 Q23 41 30 43',stroke='#11bae3',width=3))
    if name == 'box3d':
        return (path('M11 16 L43 10 L54 20 V47 L22 54 L11 43 Z','#482699',WHITE,2)
                +path('M11 16 L43 10 L54 20 L22 27 Z','#e8ddff','none')
                +path('M22 27 L54 20 V47 L22 54 Z','#9565ff',WHITE,2)
                +path('M11 16 L22 27 M30 33 L46 29 V41 L30 45 Z',width=2))
    if name == 'storybook':
        return (rect(8,18,48,34,'#7f194b',4)
                +path('M32 19 Q22 11 9 14 V46 Q22 43 32 51 Z','#fff0e4','none')
                +path('M32 19 Q42 11 55 14 V46 Q42 43 32 51 Z',WHITE,'none')
                +path('M32 20 V49',stroke='#efadbd',width=2)
                +rect(14,22,13,7,'#ed4684',3.5)+rect(14,33,12,3,'#b17f98',1.5)
                +rect(37,22,13,9,'#8769ed',2)+path('M38 37 H49',stroke='#e79aaf',width=2)
                +circle(45,37,3,'#d72e68'))
    white='#ffffff'
    if name == 'files':
        return path('M12 23 V17 H28 L33 23 H52 V47 H12 Z', '#fff5c4', '#ffe69a',1.5)+path('M12 26 H53 L49 47 H10 Z','#ffce65','#fff0ad',1.5)
    if name == 'browser':
        # An original web-window identity: a globe inside a browser frame.
        return (rect(8,12,48,42,'#edf8ff',6)
                +path('M8 23 V18 Q8 12 14 12 H50 Q56 12 56 18 V23 Z','#bddbf3','none')
                +circle(14,18,1.4,'#648cad')+circle(19,18,1.4,'#648cad')
                +rect(25,16,24,4,'#f8fcff',2)
                +circle(32,37,12,'url(#ocean)')
                +path('M20 37 H44 M32 25 C23 31 23 43 32 49 M32 25 C41 31 41 43 32 49',stroke='#c7f4ff',width=1.3)
                +path('M22 31 Q32 35 42 31 M22 43 Q32 39 42 43',stroke='#c7f4ff',width=1.1))
    if name == 'terminal':
        return rect(9,12,46,39,'#111820',6,'#7d8590',1)+path('M17 23 L25 30 L17 37 M31 38 H44',width=2.5)
    if name == 'applications':
        cols=['#43ccff','#ff647f','#ffb84d','#65d483','#ab8bef','#59d7d7','#ffcf5f','#62a9ff','#ee7bb8']
        return ''.join(rect(13+(i%3)*14,13+(i//3)*14,10,10,c,2.5) for i,c in enumerate(cols))
    if name == 'mixer':
        return path('M18 16 V49 M32 16 V49 M46 16 V49',stroke='#ffbfce',width=2)+rect(13,25,10,7,white,2)+rect(27,37,10,7,white,2)+rect(41,20,10,7,white,2)
    if name == 'task':
        return rect(9,12,46,39,'#112c29',5,'#7be6ba',1)+path('M14 40 H23 L28 22 L33 43 L40 29 L44 35 H50',stroke='#77ffd0',width=2.4)
    if name == 'sheets':
        return rect(14,9,38,47,'#f6fff8',3)+rect(14,9,38,12,'#b8eaca',3)+''.join(rect(20+c*9,27+r*8,6,5,'#3da777' if c==0 else '#c7ead6',1) for r in range(3) for c in range(3))+rect(8,25,16,20,'#17804e',2)+path('M12 30 H20 M12 35 H20 M12 40 H20',width=1.5)
    if name == 'photos':
        petals=['#ff5870','#ff973d','#ffd746','#83d252','#36c8ac','#44aaf7','#8279ed','#d768da']
        return ''.join(f'<ellipse cx="32" cy="21" rx="8" ry="15" fill="{c}" opacity="0.9" transform="rotate({i*45} 32 32)"/>' for i,c in enumerate(petals))+circle(32,32,7,'#fff3c3')
    if name == 'fabric':
        return path('M22 14 L14 18 L8 30 L19 34 L22 28 V51 H43 V28 L46 34 L56 30 L50 18 L42 14 Q32 24 22 14 Z','#f6fcff','#d8ebff',1)+path('M26 17 Q32 25 38 17 M25 47 H39',stroke='#83b8ee',width=2)
    if name == 'score':
        return path('M28 42 V19 L47 15 V38',width=4)+path('M28 22 L47 18',width=4)+f'<ellipse cx="22" cy="43" rx="7" ry="5" fill="white"/><ellipse cx="41" cy="39" rx="7" ry="5" fill="white"/>'
    if name == 'video':
        return rect(9,16,46,35,'#f5f0ff',5)+path('M27 25 L41 34 L27 43 Z','#8650d2','none')+path('M10 16 H54 V24 H10 Z','#252432','none')+path('M18 16 L14 24 M31 16 L27 24 M44 16 L40 24',stroke='#e7dff7',width=5)
    if name == 'route':
        return path('M9 14 L24 10 L41 15 L55 10 V49 L41 54 L24 49 L9 54 Z','#e1f2dc','#edf9f0',1)+path('M24 11 V49 M41 16 V53 M10 38 L53 25',stroke='#fff',width=5)+path('M13 38 L25 34 L31 23 L48 19',stroke='#f3c969',width=3)+path('M43 15 C32 15 32 28 43 36 C54 28 54 15 43 15 Z','#fa5961','none')+circle(43,22,3,'white')
    if name == 'vj':
        return circle(32,32,23,'#242334','#c8bce6',1)+circle(32,32,17,'none','#5b526f',1)+circle(32,32,12,'none','#5b526f',1)+circle(32,32,7,'#e880d0')+circle(32,32,2,'white')+path('M49 13 L52 17 L43 38 L38 42',stroke='#dce4f3',width=3)
    if name == 'archive':
        return path('M32 10 L52 21 V43 L32 55 L12 43 V21 Z','#fff4d4','#ffffff',1)+path('M32 10 V32 M12 21 L32 32 L52 21 M32 32 V55',stroke='#d18c3a',width=2.5)
    if name == 'studio':
        return rect(8,12,48,40,'#172842',5,'#a4c3ff',1)+path('M25 24 L17 32 L25 40 M39 24 L47 32 L39 40 M35 21 L29 43',stroke='#80d1ff',width=2.8)+circle(15,18,1.7,'#ff8188')+circle(21,18,1.7,'#ffd578')+circle(27,18,1.7,'#77d49e')
    if name == 'image':
        return rect(9,12,46,40,white,4)+rect(13,16,38,30,'url(#ocean)',2)+circle(42,24,5,'#fff0a0')+path('M13 43 L25 28 L36 40 L42 33 L51 43 V46 H13 Z','#c7efcb','none')
    if name == 'pdf':
        return path('M16 8 H40 L50 19 V56 H16 Z','#fff8f4','none')+path('M40 8 V19 H50',stroke='#f2b8b8',width=1.5)+path('M24 43 Q37 14 34 25 Q35 39 44 41 Q31 34 22 45',stroke='#d7444e',width=2.3)+rect(12,15,23,9,'#c93e4c',1)+path('M16 18 V21 M21 18 V21 M26 18 V21 M30 18 V21',width=1.2)
    if name == 'aichat':
        return path('M12 16 Q12 12 18 12 H47 Q53 12 53 18 V39 Q53 44 47 44 H30 L19 53 V44 H18 Q12 44 12 38 Z',white,'none')+circle(23,28,2.4,'#289c8d')+circle(32,28,2.4,'#289c8d')+circle(41,28,2.4,'#289c8d')
    if name == 'counter':
        return rect(12,29,9,22,'#ffdab5',2)+rect(27,20,9,31,'white',2)+rect(42,11,9,40,'#ffe8c8',2)
    return rect(11,11,42,42,white,7)+rect(15,17,34,8,'#cadaef',2)+rect(15,29,14,19,'#92add1',2)+path('M34 32 H46 M34 39 H46 M34 46 H43',stroke='#91a6c7',width=2)

def classic_icon(name):
    """Paint the small-menu glyphs on a whole-pixel grid. Dots are transparent."""
    palette = {
        'K': '#000000', 'w': '#ffffff', 's': '#c0c0c0', 'g': '#808080',
        'N': '#000080', 'B': '#0000ff', 'C': '#00ffff', 'T': '#008080',
        'G': '#008000', 'L': '#00ff00', 'P': '#800080', 'M': '#ff00ff',
        'r': '#800000', 'R': '#ff0000', 'O': '#ff8000', 'Y': '#ffff00',
    }
    rows = {
        'write': """
            .KKKKKKKKK......
            .KwwwwwwswK.....
            .KwNNNNwKswK....
            .KwNNNNwKKKK..K.
            .KwwwwwwwwwK.KBK
            .KwggggggwwKKBCK
            .KwwwwwwwwKKBCNK
            .KwgggggwKYKBNK.
            .KwwwwwwKwwYKK..
            .KwgggwKYKYOK...
            .KwwwwwKYYOK....
            .KwggwKYrKKK....
            .KwwwKOKKwsK....
            .KwwwwwwwssK....
            .KKKKKKKKKKK....
            ................
        """,
        'sandbox': """
            .......KK.......
            .....KKwwKK.....
            ....KwCCCCNK....
            ....KCwwBBNK....
            ....KCCCNBBK....
            ....KCCCNBBK....
            ...KKKKNNKKKK...
            .KKwwKKKKKKwwKK.
            KwLLLLGKKYYYYOrK
            KLwwLGGKKOYOOrrK
            KLLLGGGKKOOOrrrK
            KLLLGGGKKOOOrrrK
            KLLLGGGKKOOOrrrK
            .KKLGKK..KKOrKK.
            ...KK......KK...
            ................
        """,
        'stage': """
            ................
            .KKKK......KKKK.
            .KwsNK....KNswK.
            ..KsgK....KgsK..
            ..KwwK....KwwK..
            .KPPCCPPPPYYPPK.
            .KPPCCCMMYYYPPK.
            .KPPMCCwwYYOPPK.
            .KPPMMwwwwOOPPK.
            .KPPMYYwwCCMPPK.
            .KPMYYYYCCCCMPK.
            .KPYYYYwMCCCCPK.
            .KNNNwNwNNwNNNK.
            .KNwwwwwwwwwwNK.
            .KNNNwNwNNwNNNK.
            .KKKKKKKKKKKKKK.
        """,
        'synth': """
            ................
            .KKKKKKKKKKKKKK.
            .KYYYYYYYYYYYYK.
            .KOKKKKKKOOOOOK.
            .KOKKLKKKwYOwYK.
            .KOKLKLKKsrOsrK.
            .KOLKKKLKOOOOOK.
            .KOKKKKKKrrrrrK.
            .KKKKKKKKKKKKKK.
            .KwwKwwKwwKwwwK.
            .KwwKwwKwwKwwwK.
            .KwwKwwKwwKwwwK.
            .KwwswwswwswwwK.
            .KwwswwswwswwwK.
            .KKKKKKKKKKKKKK.
            ................
        """,
        'town': """
            ................
            ......NNNN......
            ...CCN....NCC...
            ...BT......BT...
            ....K......K....
            ...KRK....KGK...
            ..KRORK..KGLGK..
            .KRORrrKKGLGGTK.
            KRRrrrKBCKGGTTTK
            .KwwsKBBCCKwwsK.
            .KYwKBBBCBNKYsK.
            .KwsKNNNNNNKwsK.
            .KYwKwwwwssKYsK.
            .KwsKYwKKYsKwsK.
            .KKKKKKKKKKKKKK.
            ................
        """,
        'msh': """
            ......KKKK......
            ....KKwCCCKK....
            ..KKwwTTTTCTKK..
            .KwCTNNNNNNTCTK.
            .KCTNNNNNNLNNTK.
            .KCNwNNNNLLLNTK.
            .KCNwwNNNNLNNTK.
            .KCNNwwNNNNNNTK.
            .KCNNNwwNNNNNTK.
            .KCNNwwNNNNNNTK.
            .KCNwwNNNNNNNTK.
            .KCTwNNNwwwwNTK.
            .KTCTNNNNNNTTTK.
            ..KKCTTTTTTTKK..
            ....KKTTTTKK....
            ......KKKK......
        """,
        'dso': """
            ................
            KKKKKKKKKKKKKKKK
            KwwwwwwwwwwwwwgK
            KwKKKKKKKKKKKKgK
            KwKNNYYNTNNTKsgK
            KwKTYYYYTTTYKwgK
            KwKYYTTYYTYYKggK
            KwKYNTNNYYYNKsgK
            KwKTTTTTTTTTKsgK
            KwKNCCCCTTCCKKgK
            KwKTCTTCTTCTKLgK
            KwKCCTNCCCCTKKgK
            KwKKKKKKKKKKKsgK
            KsgggggggggggggK
            KKKKKKKKKKKKKKKK
            ................
        """,
        'looper': """
            .....KKKKKK.....
            ...KKwCwwCCKK...
            ..KwCCBwwBBCCK..
            .KwCBNNNNNNNBCK.
            .KCBNNNNNNNNBCK.
            KwBNwwNNNNwwNBCK
            KCBwCCwNNwCCwBCK
            KwwCNNNwwNNNCwwK
            KwwCNNNwwNNNCwwK
            KCBwNNwNNwNNwBCK
            KCBNwwNNNNwwNBCK
            .KCBNNNNNNNNBCK.
            .KTCBNNNNNNBCTK.
            ..KTCBBwwBBCTK..
            ...KKCCwwCCKK...
            .....KKKKKK.....
        """,
        'flow': """
            ................
            ..........KKKKKK
            ..........KwwwwK
            ........NNKwLLGK
            .......NB.KgGGGK
            .KKKKK.B..KKKKKK
            .KwwwKNB........
            .KwCCKN.........
            .KwBBKN.........
            .KgggKNB........
            .KKKKK.B..KKKKKK
            .......NB.KwwwwK
            ........NNKwYYOK
            ..........KgOOOK
            ..........KKKKKK
            ................
        """,
        'story': """
            ................
            ....K...........
            ...KwK..K.......
            ..KwMMKKwK..K...
            .KwMMPKwRRKKwK..
            .KMMPKwRORKwYOK.
            ..KMPKRRrKwYOOrK
            ...KK.KrrKOOrrK.
            .......KK.KrrK..
            ...........KK...
            ....RRR.........
            .KKKKRKKKKKKKKK.
            .KwCwRwCwwwCwgK.
            .KNNNRNNNNNNNgK.
            .KKKKRKKKKKKKKK.
            .....R..........
        """,
        'party': """
            .........Y......
            ....CC..YYY..MR.
            ....BT...Y...P..
            .M....R.....B...
            .PR...r..CC..BK.
            ....K....T......
            ...YKwK....YY.MP
            ..YOKwwK.....O..
            ....KYRPK.CT....
            ...KYYRRPK.....C
            ...KYYYRROK.MR..
            ..KRRYYOK...P...
            ..KRRROK...GO...
            .KYYROK....G....
            .KYOK...........
            .KKK............
        """,
        'aihub': """
            ................
            ..KKK......KKK..
            ..KwK......KwK..
            ..KCK......KCK..
            ...NN.KKKK.NN...
            ....NKwCCCKN....
            ....KCBNNBCK....
            KKKKKBNMMNBKKKKK
            KwCTKBNwMNBKTCwK
            KKKKKNBNNBNKKKKK
            ....NKBBBBKN....
            ...NK.KKKK.KN...
            ..KCK......KCK..
            ..KwK......KwK..
            ..KKK......KKK..
            ................
        """,
        'xrbridge': """
            ................
            ................
            .....KKKKKK.....
            ....KwssssgK....
            ...KsgKKKKsgK...
            ..KKKKKKKKKKKK..
            .KwwwwwwwwwwsgK.
            KswCCNNNNNNMMPgK
            KgCCNNNNNNMMPPgK
            KgCNNBNNNMMNPPgK
            KgNNBBBNNNNNNPgK
            KggNBNNggNNNNggK
            .KgggggKKgggggK.
            ..KKKKK..KKKKK..
            ................
            ................
        """,
        'devhub': """
            ....KKKKKKKK....
            ....KwwwwwwK....
            ....KwBBNLGK....
            ....KgNNNNgK....
            ....KggggggK....
            ....KKKKKKKK....
            .......KN.......
            ...KKKKKKKKKK...
            ...N........N...
            KKKKKKK..KKKKKKK
            KwwwwwK..KwwwwwK
            KwBBNLK..KwBBNLK
            KgNNNgK..KgNNNgK
            KgggggK..KgggggK
            KKKKKKK..KKKKKKK
            ................
        """,
        'desklink': """
            ................
            KKKKKKKKKK......
            KwwwwwwwgK..N...
            KwNCCCTTgK..NN..
            KwNBBBBBgKNNNNN.
            KwNBBBBBgK..NN..
            KsggggKKKKKKKKKK
            KKKKKKKwwwwwwwgK
            ...gsgKwNCCCCBgK
            ..ggggKwNBBBBBgK
            ..N...KwNBBBBBgK
            .NN...KsgggggggK
            NNNNN.KKKKKKKKKK
            .NN......KggK...
            ..N.....KssssK..
            .......KKKKKKKK.
        """,
        'arch-installer': """
            ......KKKK......
            ......KwCK......
            ......KwCK......
            ......KwCK......
            ...KKKKwCKKKK...
            ...KwCCCCCTTK...
            ....KwCCCTTK....
            .....KwCTTK.....
            ..KKKKKTTKKKKK..
            ..KwwwwKKwwwsK..
            .KwssssssssssgK.
            .KKKKKKKKKKKKKK.
            .KwssgggggssLgK.
            .KggggggggggggK.
            .KKKKKKKKKKKKKK.
            ................
        """,
        'agent_vm': """
            ......KKKK......
            ....KKwYYOKK....
            ..KKwYONNOOOKK..
            .KwYNNNwwNNNrOK.
            .KYNNwwssggNNrK.
            .KYNwssgggggNrK.
            .KYNKwwggNNKNrK.
            .KYNKwNNNNNKNrK.
            .KYNKNwNNNNKNrK.
            .KYNKwNNwwNKNrK.
            .KONKNNNNNNKNrK.
            ..KONKKKKKKNrK..
            ...KONNNNNNrK...
            ....KKOOrrKK....
            ......KrrK......
            .......KK.......
        """,
        'splash': """
            .......N........
            ......NwN.......
            ......NwCN......
            .....NwCCN......
            ....NwCCCCN.....
            ...NwCCCCCBN....
            ...NwCCCCCBN....
            ..NwCCCCCCBBN...
            ..NwCCCCCCBBN...
            ..NwCCCCCBBBN...
            ...NCCCTTBBN....
            .C..NBBBBBN..C..
            T...CNNNNNCC..T.
            TTC..........CTT
            ..TTCCCCCCCCTT..
            ....TTTTTTTT....
        """,
        'box3d': """
            ................
            .....NNNNNNNNNN.
            ....NwMMMMMMMPN.
            ...NwMwMMMMMPPN.
            ..NwMMwMMMMPPPN.
            .NwwwwwwwwwPPPN.
            .NwBBBwBBBwPPPN.
            .NwBBBwBBBwPPPN.
            .NwBBBwwwwwwwwN.
            .NwBBwBBBBwPPN..
            .NwBwBBBBBwPN...
            .NwwBBBBBBwN....
            .NwwwwwwwwN.....
            .NNNNNNNNN......
            ................
            ................
        """,
        'storybook': """
            ................
            ................
            ..KKKK....KKKK..
            .KwwwwKKKKwwwwK.
            KKwwwwwKwwwwwwKK
            KPKBBBwKwRRRwKPK
            KPKBCBwKwRORwKPK
            KPKwwwwKwwwwwKPK
            KPKgggwKwgggwKPK
            KPKwwwwKwwwwwKPK
            KPKgBgwKwggTgKPK
            KPKwwwwKwwwwwKPK
            KPKKKKKKKKKKKKPK
            KPPPPPPKKPPPPPPK
            KKKKKKK..KKKKKKK
            ................
        """,
        'fab': """
            .......KK.......
            .....KKwwKK.....
            ...KKwYYYYYKK...
            .KKwYYrrrrYYOKK.
            .KwYYrOOOOrYOOK.
            .KOOYYwwwwYYrrK.
            .KwOOOYYYYrrrrK.
            .KwOOOOrrrYYwrK.
            .KwOOOOrrrYYwrK.
            .KwOOOOrrrrYrrK.
            .KwOOOOrrYYYrrK.
            .KwOOOOrrwrrrrK.
            ..KKOOOrwwrrKK..
            ....KKOrrrKK....
            ......KKKK......
            ................
        """,
        'calculator': """
            KKKKKKKKKKKKKKKK
            KwwwwwwgYYYYYYrK
            KwsssssgYOOOOOrK
            KwssKssgYOOOOOrK
            KwsKKKsgYOKKKOrK
            KwssKssgYOOOOOrK
            KwsssssgYOOOOOrK
            KgggggggrrrrrrrK
            KwwwwwwgYYYYYYrK
            KwsssssgYOOOOOrK
            KwsKsKsgYOKKKOrK
            KwssKssgYOOOOOrK
            KwsKsKsgYOKKKOrK
            KwsssssgYOOOOOrK
            KgggggggrrrrrrrK
            KKKKKKKKKKKKKKKK
        """,
        'settings': """
            ......KKKK......
            .....KwssgK.....
            ..KK.KwssgK.KK..
            .KwwKKwssgKKwgK.
            .KwssssssssssgK.
            ..KssgKKKKgsgK..
            KKwsgKwwsgKssgKK
            KwssKwgKKsgKssgK
            KwssKwgKKsgKssgK
            KKwssKsgggKssgKK
            ..KwsgKKKKssgK..
            .KwwsssssssssgK.
            .KsgKKsssgKKggK.
            ..KK.KsssgK.KK..
            .....KggggK.....
            ......KKKK......
        """,
        'mixer': """
            ................
            KKKKKKKKKKKKKKKK
            KwwwwwwwwwwwwwgK
            KwsgKssgKssgKsgK
            KwsgKssgKssgKsgK
            KwwYYKsgKssgKsgK
            KwOrrKsgKssgKsgK
            KwsgKssgKswCCKgK
            KwsgKssgKsTBBKgK
            KwsgKssgKssgKsgK
            KwsgKswLLKsgKsgK
            KwsgKsGGGKsgKsgK
            KwsgKssgKssgKsgK
            KsgggggggggggggK
            KKKKKKKKKKKKKKKK
            ................
        """,
    }[name].split()
    if len(rows) != 16 or any(len(row) != 16 for row in rows):
        raise ValueError(f'{name} must be a 16 by 16 grid')

    # Batch horizontal spans of the same ink into one filled path per color.
    spans = {}
    for y, row in enumerate(rows):
        x = 0
        while x < len(row):
            ink = row[x]
            end = x + 1
            while end < len(row) and row[end] == ink:
                end += 1
            if ink != '.':
                spans.setdefault(ink, []).append(f'M{x} {y}H{end}V{y+1}H{x}Z')
            x = end
    body = ''.join(f'<path fill="{palette[ink]}" d="{"".join(parts)}"/>' for ink, parts in spans.items())
    return svg(body,16)

def pixel_icon(name):
    """Deliberately hand-grid 16px artwork with the classic 16-color palette."""
    grid=[['' for _ in range(16)] for _ in range(16)]
    def box(x,y,w,h,c):
        for yy in range(max(0,y),min(16,y+h)):
            for xx in range(max(0,x),min(16,x+w)): grid[yy][xx]=c
    def dot(x,y,c): box(x,y,1,1,c)
    navy='#000080'; black='#000000'; gray='#808080'; light='#c0c0c0'; white='#ffffff'; teal='#008080'; yellow='#ffff00'
    if name=='files':
        box(1,4,13,10,black);box(2,2,5,3,black);box(3,3,3,2,yellow)
        box(2,5,11,8,'#808000');box(3,6,12,8,black)
        box(4,7,10,6,yellow);box(4,7,9,1,white)
    elif name=='browser':
        for y in range(1,15):
            for x in range(1,15):
                d=(x-7.5)**2+(y-7.5)**2
                if d<47: dot(x,y,navy if d>32 else '#0000ff')
        for x,y in [(5,3),(6,3),(4,4),(5,4),(3,5),(4,5),(5,5),(5,6),(6,7),(7,8),(8,9),(8,10),(9,11),(9,12),(10,5),(11,5),(10,6)]: dot(x,y,'#00ff00')
        box(5,2,4,1,'#00ffff')
    elif name=='route':
        box(1,3,5,11,black);box(6,1,5,11,black);box(11,3,4,11,black)
        box(2,4,4,9,'#008000');box(6,2,5,9,'#00ff00');box(11,4,3,9,'#008000')
        box(3,8,9,2,yellow);box(7,3,2,9,white);box(10,5,3,3,'#ff0000');dot(11,8,'#ff0000')
    elif name=='photos':
        box(1,5,14,9,black);box(2,6,12,7,light);box(3,3,5,3,black);box(4,4,3,2,gray)
        box(5,7,7,5,gray);box(6,6,5,7,gray);box(6,8,5,3,black);box(7,7,3,5,black)
        box(8,8,2,2,'#000080');dot(8,8,'#00ffff');box(2,6,2,2,white);box(12,6,2,1,white)
    elif name=='vj':
        for y in range(1,15):
            for x in range(1,15):
                d=(x-7.5)**2+(y-7.5)**2
                if d<47: dot(x,y,black if d>36 else light)
        box(4,4,3,2,white);box(3,6,2,3,'#00ffff');box(10,9,3,2,'#ff00ff');box(8,11,3,2,'#0000ff')
        box(6,6,4,4,gray);box(7,7,2,2,black)
    elif name=='scope':
        # A code treemap and loupe, drawn on whole pixels for small menus.
        box(1,1,12,12,black);box(2,2,10,10,white);box(3,3,8,8,navy)
        box(3,3,3,4,'#00ffff');box(7,3,4,2,teal);box(7,6,4,1,'#00ff00')
        box(3,8,3,3,'#0000ff');box(7,8,3,3,yellow)
        box(8,7,5,1,black);box(7,8,1,5,black);box(13,8,1,5,black)
        box(8,13,5,1,black);box(8,8,5,5,light);box(9,9,3,3,navy)
        box(9,9,2,1,'#00ffff');dot(9,10,white)
        box(13,13,2,2,black);dot(13,13,gray);dot(15,15,black)
    elif name in ('terminal','task','studio','app','vj','mixer'):
        box(1,1,14,11,black);box(2,2,12,9,light);box(3,3,10,7,navy if name=='terminal' else black);box(5,12,6,1,gray);box(4,13,8,2,light);box(3,15,10,1,black)
        if name=='terminal':
            dot(4,5,white);dot(5,6,white);dot(4,7,white);box(7,7,3,1,white)
        elif name=='studio':
            box(4,4,7,1,'#00ffff');box(4,6,5,1,white);box(4,8,8,1,'#ffff00')
        else:
            for i,h in enumerate([2,5,3,6]): box(4+i*2,10-h,1,h,'#00ff00' if name=='task' else ['#ff0000',yellow,'#00ffff','#ff00ff'][i])
    elif name=='applications':
        for i,c in enumerate(['#ff0000','#00ff00','#0000ff',yellow]):
            x=1+(i%2)*7;y=1+(i//2)*7;box(x+1,y+1,6,6,black);box(x,y,6,6,c);box(x,y,6,1,white);box(x,y,1,6,white)
    else:
        box(3,0,8,1,black);box(2,1,12,15,black);box(3,1,7,13,white);box(10,4,3,10,white);box(10,1,1,3,gray);box(11,2,1,2,gray);box(12,3,1,1,gray)
        if name=='sheets':
            for y in [5,8,11]: box(4,y,8,1,teal)
            for x in [4,8,11]: box(x,5,1,7,teal)
        elif name in ('photos','image','fabric'):
            box(4,5,8,7,'#00ffff');box(5,9,6,3,'#008000');box(7,7,3,5,'#008000');box(9,6,2,2,yellow)
            if name=='fabric': box(6,7,4,6,'#ff00ff')
        elif name in ('score','video'):
            box(8,5,1,7,navy);box(8,5,4,1,navy);box(11,5,1,5,navy);box(5,11,3,2,navy);box(9,9,3,2,navy)
            if name=='video': box(4,5,2,8,black)
        elif name=='pdf':
            box(3,5,10,3,'#ff0000');box(5,9,6,1,gray);box(5,11,5,1,gray)
        elif name=='aichat':
            box(4,5,8,6,navy);box(5,6,6,4,white);dot(6,8,black);dot(9,8,black);dot(5,11,navy)
        elif name=='counter':
            box(4,10,2,3,'#ff0000');box(7,8,2,5,'#008000');box(10,6,2,7,'#0000ff')
        else:
            box(5,6,6,6,'#808000');box(6,5,5,1,yellow);box(5,6,1,5,yellow);box(11,7,1,5,gray)
    body=''
    for y,row in enumerate(grid):
        x=0
        while x<16:
            c=row[x]; end=x+1
            while end<16 and row[end]==c: end+=1
            if c: body+=rect(x,y,end-x,1,c)
            x=end
    return svg(body,16)

def scope_icon(style):
    """A lit code treemap under a loupe; each desktop keeps its own material."""
    if style == 'windows-2000':
        return pixel_icon('scope')
    defs = ('<defs><linearGradient id="scope-bg" x2="0.8" y2="1">'
            '<stop stop-color="#183f62"/><stop offset="1" stop-color="#092539"/>'
            '</linearGradient><linearGradient id="scope-glass" x2="0.7" y2="1">'
            '<stop stop-color="#eaffff"/><stop offset="1" stop-color="#7fcfdb"/>'
            '</linearGradient><linearGradient id="scope-tile" x2="0.6" y2="1">'
            '<stop stop-color="#2bc6bf"/><stop offset="1" stop-color="#087d9b"/>'
            '</linearGradient></defs>')
    # A few generously separated cells keep the identity readable at dock size.
    cells = (rect(13,14,13,17,'#64e3d2',2)
             +rect(29,14,19,7,'#48b8e9',2)
             +rect(29,24,19,7,'#a0efcc',2)
             +rect(13,34,13,14,'#458fce',2)
             +rect(29,34,19,14,'#f4cc76',2))
    lines = ''.join(rect(17,y,w,1.5,'#efffff',0.75) for y,w in [(18,5),(22,4),(37,5),(41,3)])
    loupe = (path('M43 48 L48 43 L57 52 Q60 55 57 58 Q54 60 51 57 Z','#092638','none')
             +path('M45 48 L48 45 L55 52 Q58 55 55 57 Q54 58 52 56 Z','url(#scope-glass)','none')
             +circle(40,40,12,'#092638')
             +circle(40,40,10.5,'url(#scope-glass)')
             +circle(40,40,8,'#123a50')
             +rect(35,35,4,9,'#79ead9',1)+rect(41,35,4,4,'#56b9ed',1)
             +rect(41,41,4,3,'#f4cc76',1)
             +circle(35.5,35.5,1,'#efffff'))
    board = rect(9,10,43,42,'url(#scope-bg)',5)+cells+lines
    if style == 'omarchy':
        # Filled contours avoid overlapping stroke caps at tiny icon sizes.
        ink = '#d5dce8'
        body = (path('M10 11 H52 V27 H49 V14 H28 V21 H49 V24 H28 V31 '
                     'H13 V33 H28 V52 H10 Z M13 14 V28 H25 V14 Z '
                     'M13 36 V49 H25 V36 Z',ink,'none')
                +path('M40 29 A11 11 0 0 1 49.01 46.31 L57 54.3 L54.3 57 '
                      'L46.31 49.01 A11 11 0 1 1 40 29 Z '
                      'M40 32 A8 8 0 1 0 40 48 A8 8 0 1 0 40 32 Z',ink,'none')
                +rect(35,35,3,10,ink,0.5)+rect(41,35,4,4,ink,0.5)
                +rect(41,42,4,3,ink,0.5))
    elif style == 'macos':
        body = mac_tile('url(#scope-bg)')+cells+lines+loupe
    elif style == 'ios':
        body = (path('M17 1 H47 C59 1 63 5 63 17 V47 C63 59 59 63 47 63 '
                     'H17 C5 63 1 59 1 47 V17 C1 5 5 1 17 1 Z','url(#scope-tile)','none')
                +board+loupe)
    elif style == 'android':
        body = (circle(32,32,31,'#d6f4ef')
                +f'<g transform="translate(5 5) scale(0.84)">{board}{loupe}</g>')
    elif style == 'windows':
        body = (rect(5,6,42,43,'#b0e8ed',4)
                +rect(7,8,42,43,'#439ec2',4)+board+loupe)
    else:
        raise ValueError(f"Unknown icon style: {style}")
    return svg(defs+body)

def tile_colors(name, style):
    color = '#e5a044' if name == 'archive' else COLORS[name]
    if style in ('macos','ios'):
        color = {'applications':'#555fc9','browser':'#087dff','files':'#009fff',
                 'mixer':'#ff285b','task':'#00a66a','sheets':'#009649','fabric':'#147dff',
                 'score':'#ff6417','video':'#7130e8','route':'#28a647','vj':'#af22d1',
                 'archive':'#e98906','studio':'#175ad9','image':'#227fff','pdf':'#ec3039',
                 'aichat':'#009c88','counter':'#ff573b'}.get(name,color)
    top = tint(color,.04 if style in ('macos','ios') else .16)
    defs = (gradient('tile',top,tint(color,-.18))
            +gradient('ocean','#20c9f5','#096ade')+SHINE)
    return color, '<defs>'+defs+'</defs>'

def icon(name, style):
    if name == 'calendar': return calendar(style)
    if name == 'scope': return scope_icon(style)
    if style == 'windows-2000':
        if name in PALETTES or name == 'mixer': return classic_icon(name)
        return pixel_icon(name)
    if style == 'omarchy' and (name in OUTLINES or name in PALETTES):
        return svg(mono_symbol(name))
    if name in PALETTES:
        top, color = PALETTES[name]
        defs = '<defs>'+gradient('tile',top,color)+(SHINE if style=='macos' else '')+'</defs>'
    else:
        color, defs = tile_colors(name, style)
    art=symbol(name)
    if style=='macos':
        tile='#f7f8fa' if name in ('photos','route') else 'url(#tile)'
        body=mac_tile(tile)+art+mac_glint()
        if name=='files':
            # Layered documents in a folder, with no platform mascot or face.
            body=(mac_tile('#f5eee3')
                  +path('M10 22 V18 Q10 15 14 15 H26 L32 21 H50 Q54 21 54 25 V47 H10 Z','#71c7e5','none')
                  +rect(20,18,25,29,'#d7e3ee',3)
                  +rect(17,21,28,27,'#ffffff',3)
                  +path('M22 26 H38 M22 30 H34',stroke='#aec6d9',width=1.7)
                  +path('M10 31 Q10 29 13 29 H52 Q55 29 54 32 L50 48 Q49 51 46 51 H13 Q10 51 10 48 Z','url(#ocean)','none')
                  +path('M14 32 H50',stroke='#b6efff',width=1.2)
                  +rect(17,40,13,3,'#c2f3ff',1.5)+mac_glint())
    elif style=='ios':
        # Current iOS: full-bleed continuous corners, layered color and a
        # soft surface shading. Original symbols, never platform app mascots.
        tile = '#f9fafc' if name in ('photos','route','files') else 'url(#tile)'
        if name=='files':
            art=path('M10 23 V17 H28 L33 23 H54 V49 H10 Z','#ffda66','none')+path('M10 27 H55 L50 49 H9 Z','#ffba08','none')
        outline='M17 1 H47 C59 1 63 5 63 17 V47 C63 59 59 63 47 63 H17 C5 63 1 59 1 47 V17 C1 5 5 1 17 1 Z'
        body=path(outline,tile,'none')+art
    elif style=='android':
        # Pixel's adaptive circle mask with saturated foreground layers.
        # Keep all artwork inside the mask's safe zone.
        if name in PALETTES:
            body = circle(32,32,31,'url(#tile)')+f'<g transform="translate(5 5) scale(0.84)">{art}</g>'
        else:
            body=(circle(32,32,31,tint(color,.80))
                  +f'<g transform="translate(7 7) scale(0.78)">{art}</g>')
    elif style=='windows':
        # Fluent-like silhouette and restrained two-tone color; no macOS tile.
        if name=='applications':
            body=''.join(rect(10+x*24,10+y*24,20,20,'#168df5') for x in range(2) for y in range(2))
        elif name=='browser':
            body=circle(32,32,24,'url(#ocean)')+path('M11 39 C9 14 34 8 46 22 C32 12 13 23 22 38 C29 48 44 44 53 36 C49 60 16 62 11 39 Z','#29c6a4','none')+path('M17 35 C24 24 40 24 51 32',stroke='#b4fff0',width=3)
        elif name in ('sandbox','fab','msh','synth','dso','looper','xrbridge','desklink',
                      'arch-installer','agent_vm','box3d','storybook'):
            return svg(art)
        elif name in PALETTES:
            body = rect(6,7,52,52,tint(color,-.24),8)+rect(6,5,52,51,'url(#tile)',8)+art
        elif name in ('route','sheets','photos','image','pdf','video','files'): body=art
        else: body=rect(6,6,52,52,color,6)+art
    else:
        # Omarchy uses one ink color; the renderer can tint this semantic icon.
        glyph={
            'files':'M10 20 H27 L32 26 H54 V51 H10 Z M10 20 V14 H27 L32 20 H50 V26',
            'browser':'M32 10 A22 22 0 1 0 32 54 A22 22 0 1 0 32 10 M10 32 H54 M32 10 C19 22 19 42 32 54 M32 10 C45 22 45 42 32 54',
            'terminal':'M10 14 H54 V50 H10 Z M18 24 L26 31 L18 38 M33 39 H44',
            'applications':'M12 12 H26 V26 H12 Z M38 12 H52 V26 H38 Z M12 38 H26 V52 H12 Z M38 38 H52 V52 H38 Z',
            'mixer':'M17 12 V52 M32 12 V52 M47 12 V52 M11 23 H23 M26 42 H38 M41 31 H53',
            'task':'M9 40 H20 L27 14 L35 50 L43 25 L49 36 H56',
            'score':'M27 44 V16 L49 12 V39 M27 21 L49 17 M27 44 C12 35 11 52 23 49 Z M49 39 C34 30 33 47 45 44 Z',
            'sheets':'M15 8 H49 V56 H15 Z M22 22 H43 M22 31 H43 M22 40 H43 M30 22 V48 M39 22 V48',
            'photos':'M32 10 C49 -2 58 23 43 26 C65 34 45 55 36 41 C30 63 9 46 23 36 C1 36 12 11 26 23 Z',
            'video':'M9 15 H55 V50 H9 Z M26 25 L42 33 L26 42 Z',
            'route':'M9 16 L24 10 L42 16 L55 10 V49 L42 55 L24 49 L9 55 Z M24 10 V49 M42 16 V55',
            'studio':'M23 21 L12 32 L23 43 M41 21 L52 32 L41 43 M37 13 L27 51',
            'fabric':'M22 13 L12 18 L6 30 L18 35 L21 28 V53 H43 V28 L46 35 L58 30 L52 18 L42 13 Q32 24 22 13 Z',
            'vj':'M32 9 A23 23 0 1 0 32 55 A23 23 0 1 0 32 9 M32 25 A7 7 0 1 0 32 39 A7 7 0 1 0 32 25 M51 13 L55 19 L44 43',
            'aichat':'M10 13 H54 V43 H29 L18 54 V43 H10 Z M20 26 H44 M20 34 H38',
            'counter':'M13 33 H22 V52 H13 Z M28 23 H37 V52 H28 Z M43 12 H52 V52 H43 Z',
            'image':'M9 12 H55 V52 H9 Z M10 46 L25 28 L38 41 L45 32 L55 44 M43 19 A4 4 0 1 0 43 27 A4 4 0 1 0 43 19',
            'pdf':'M16 8 H39 L50 19 V56 H16 Z M39 8 V19 H50 M24 43 Q37 14 34 25 Q35 39 44 41 Q31 34 22 45',
        }.get(name,'M11 11 H53 V53 H11 Z M11 24 H53 M25 24 V53')
        body=path(glyph,stroke='#d5dce8',width=2.6)
    return svg(defs+body)

FILE_KINDS = {'folder':'files','generic':'app','image':'image','text':'app','code':'studio','audio':'score','video':'video','archive':'archive','pdf':'pdf'}

def file_icon(kind, style):
    """Document identities use the same hot-loaded catalog as application icons."""
    app = FILE_KINDS[kind]
    if style == 'windows-2000':
        return pixel_icon(app)
    if style == 'omarchy':
        return (FILE_ICONS / (('file' if kind == 'generic' else kind) + '.svg')).read_text()
    if kind == 'folder':
        back, front = ('#81d4ff','#2199ed') if style in ('macos','ios') else ('#ffe39b','#fabb32')
        body = path('M5 18 V12 H27 L34 18 H58 V52 H5 Z',back,'none') + path('M5 24 H59 L54 52 H5 Z',front,'none')
    else:
        body = symbol(app)
    _, defs = tile_colors(app,style)
    return svg(defs+body)

if __name__=='__main__':
    for style in ['omarchy','macos','windows','windows-2000','ios','android']:
        out=ROOT/style/'icons';out.mkdir(parents=True,exist_ok=True)
        names = COLORS.keys() | PALETTES.keys() | {'calendar'}
        if style == 'omarchy':
            names.update(OUTLINES)
        for name in sorted(names):
            (out/f'{name}.svg').write_text(icon(name,style))
        if style == 'omarchy' and not (ROOT.parent.parent / 'apps/apps/Cargo.toml').is_file():
            print('Keeping the checked-in Omarchy file icons. Refreshing them requires makepad/apps at apps/apps.')
            continue
        for kind in FILE_KINDS: (out/f'file-{kind}.svg').write_text(file_icon(kind,style))
