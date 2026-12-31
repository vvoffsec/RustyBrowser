# Filter lists

The browser blocks ads and trackers with these lists. They are unchanged copies of the lists at https://easylist.to:

- `easylist.txt`: EasyList, for ads
- `easyprivacy.txt`: EasyPrivacy, for trackers

They are by [The EasyList authors](https://easylist.to/) and not under the license of the rest of RustyBrowser. The authors let people choose between the GPL 3.0 or later and the [Creative Commons Attribution-ShareAlike 3.0 license](https://creativecommons.org/licenses/by-sa/3.0/) or later. We use the second one. See [their license page](https://easylist.to/pages/licence.html). `build.rs` turns the lists into the form that the `adblock` crate reads fastest, and leaves out what the browser doesn't use. That form is under the same license as the lists.

Lists under the GPL alone, such as those of uBlock Origin, can't be added here, because the browser is under the MPL.

## How to update them

Ads change all the time, so do this before each release:

1. Download both files again:

   ```sh
   curl -sSf https://easylist.to/easylist/easylist.txt -o lists/easylist.txt
   curl -sSf https://easylist.to/easylist/easyprivacy.txt -o lists/easyprivacy.txt
   ```

2. Run `cargo test --locked blocking::` and `cargo test --locked --test page ads -- --ignored`. They check some known ads, trackers and parts of websites that must still load.
