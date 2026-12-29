# Chrome draft and discovery verification

On Windows, the local fixture had an editable div containing a paragraph
with a single BR, two hidden native file inputs and a third input inside a
disabled fieldset. It listened for changes but had no send or submit action.
The browser ran its normal profile. All draft mutations targeted the fixture.

## Paragraphs

The original bridge rejected a replacement of 60 UTF-16 code units as 64.
Reading the actual editor through Synapse showed four paragraphs, including
one blank paragraph and a supplementary Unicode character. Chrome's rendered
text added paragraph separators. See [MDN on innerText](https://developer.mozilla.org/en-US/docs/Web/API/HTMLElement/innerText).

After reloading Chrome Bridge 0.1.2 through Synapse, the same replacement
passed both reads. Independently joining each paragraph's textContent with
one newline reproduced the input. A longer replacement of 1,023 characters
also matched exactly. An input listener that substituted a different
13-character value for a 13-character request produced the expected
postcondition failure. Replacing it with three paragraphs retained the
empty middle paragraph.

## Direct file assignment

Before the fix an explicit selector for a hidden input failed the visibility
check. In the updated bridge, Synapse set a local PDF directly on the
fixture's hidden document input. The page's change listener reported
114,303 bytes and the image input remained empty. A selector covering both
enabled inputs was rejected, as was the input in the disabled fieldset.
After clear, the listener reported empty and all three file lists had length
zero. The fixture tab and its loopback server were closed.

## Window discovery

The host had a terminal in front, with Chrome and Edge visible. The original
0.1.0 server refused an unbound list because there was no unique owner.
Explicit enumeration through the live Chrome bridge returned seven tabs for
Chrome. Edge was a separate browser without a matching Chrome window.
Discovery lists native candidates and does not imply a bridge connection
for each browser. See [Chrome tab query scope](https://developer.chrome.com/docs/extensions/reference/api/tabs#method-query).

An isolated HTTP session on the newly built 0.1.1 executable returned two
choices for the same desktop. The numeric HWNDs appeared in independent
Win32 EnumWindows snapshots before and after the call. Both titles matched
GetWindowTextW. The response contained no selected HWND, mutation or tab
rows. In the same session, selecting a tab without a window still refused
the ambiguous request. The shared daemon stayed running throughout.
