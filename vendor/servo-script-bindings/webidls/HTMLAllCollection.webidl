/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://html.spec.whatwg.org/multipage/#the-htmlallcollection-interface
// shortcut: names and indices only work through item() and namedItem(), for when pages use
// document.all[0] without looking whether there is a document.all.
[Exposed=Window]
interface HTMLAllCollection {
  readonly attribute unsigned long length;
  Element? item(unsigned long index);
  Element? namedItem(DOMString name);
};
