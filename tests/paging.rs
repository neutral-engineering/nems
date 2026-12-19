//! `upnp::browse_children` against a ContentDirectory that pages the way
//! real servers do (the fake in `common`): a folder bigger than one page
//! arrives whole and in order, whatever the server says its total is, and
//! paging stops at `MAX_CHILDREN`. A LAN server's flat "All Music" view or a
//! WiiM's USB library folder easily holds more than one page.
//!
//! Hermetic: the fake listens on 127.0.0.1 only.

mod common;

use std::num::NonZeroU32;
use std::time::Duration;

use common::Fake;
use nems::model::ObjectId;
use nems::upnp::{self, DidlObject, MAX_CHILDREN, UpnpError};

/// The page size `browse_children` asks for (private to `upnp`).
const PAGE: u32 = 200;

/// Browse "Album One" whole, as playing it or the web UI does. Bounded, so a
/// paging loop that never ends fails the test instead of hanging it.
async fn browse_album(fake: &Fake) -> Result<Vec<DidlObject>, UpnpError> {
    // reqwest comes without a crypto provider, and nothing else here starts
    // the nems code that installs one, so the client is nems's own.
    let http = nems::http_client_builder().build().unwrap();
    let desc = upnp::fetch_description(&http, &fake.url("/media.xml"))
        .await
        .unwrap();
    let cd = desc.service(upnp::CONTENT_DIRECTORY).unwrap().clone();
    let album = ObjectId("album1".into());
    tokio::time::timeout(
        Duration::from_secs(10),
        upnp::browse_children(&http, &cd, &album),
    )
    .await
    .expect("browse_children never finished")
}

/// A fake whose "Album One" holds `tracks` tracks (and the booklet).
async fn album_of(tracks: u32) -> Fake {
    let fake = Fake::start().await;
    fake.state.lock().unwrap().album_tracks = tracks;
    fake
}

/// What "Album One" holds, in order: `t1`…`tN`, then the booklet.
fn album_ids(tracks: u32) -> Vec<String> {
    (1..=tracks)
        .map(|n| format!("t{n}"))
        .chain(["scan".to_string()])
        .collect()
}

fn ids(objs: &[DidlObject]) -> Vec<String> {
    objs.iter().map(|o| o.meta.id.0.clone()).collect()
}

/// Full pages asked for from each of `starts`.
fn windows(starts: &[u32]) -> Vec<(u32, u32)> {
    starts.iter().map(|&s| (s, PAGE)).collect()
}

#[tokio::test]
async fn a_folder_of_451_objects_arrives_whole_and_in_order_in_three_pages() {
    let fake = album_of(450).await;
    let got = browse_album(&fake).await.unwrap();
    assert_eq!(ids(&got), album_ids(450));
    assert_eq!(fake.browse_windows(), windows(&[0, 200, 400]));
}

#[tokio::test]
async fn a_server_that_reports_no_total_is_paged_until_an_empty_page() {
    let fake = album_of(450).await;
    fake.state.lock().unwrap().total_matches = Some(0);
    let got = browse_album(&fake).await.unwrap();
    assert_eq!(ids(&got), album_ids(450));
    assert_eq!(fake.browse_windows(), windows(&[0, 200, 400, 451]));
}

#[tokio::test]
async fn a_server_that_counts_is_not_asked_past_the_total() {
    // 400 objects exactly fill two pages: asking on would be the extra trip.
    let fake = album_of(399).await;
    let got = browse_album(&fake).await.unwrap();
    assert_eq!(ids(&got), album_ids(399));
    assert_eq!(fake.browse_windows(), windows(&[0, 200]));
}

#[tokio::test]
async fn an_inflated_total_ends_on_the_first_empty_page() {
    let fake = album_of(450).await;
    fake.state.lock().unwrap().total_matches = Some(1000);
    let got = browse_album(&fake).await.unwrap();
    assert_eq!(ids(&got), album_ids(450), "what exists, once");
    assert_eq!(fake.browse_windows(), windows(&[0, 200, 400, 451]));
}

#[tokio::test]
async fn short_pages_from_a_server_that_counts_are_asked_for_from_where_they_left_off() {
    let fake = album_of(450).await;
    fake.state.lock().unwrap().browse_max = NonZeroU32::new(100);
    let got = browse_album(&fake).await.unwrap();
    assert_eq!(ids(&got), album_ids(450));
    assert_eq!(fake.browse_windows(), windows(&[0, 100, 200, 300, 400]));
}

#[tokio::test]
async fn a_folder_past_max_children_stops_at_the_cap() {
    // Pages of 150 from a server that counts 5101: the cap falls inside the
    // 34th page, so both the stop and the trim of its overshoot show.
    let fake = album_of(5100).await;
    fake.state.lock().unwrap().browse_max = NonZeroU32::new(150);
    let got = browse_album(&fake).await.unwrap();
    assert_eq!(got.len(), MAX_CHILDREN);
    assert_eq!(ids(&got), album_ids(5100)[..MAX_CHILDREN]);
    let starts: Vec<u32> = (0..34).map(|n| n * 150).collect();
    assert_eq!(
        fake.browse_windows(),
        windows(&starts),
        "no page past the cap"
    );
}

/// A choice, not an accident: a folder that fails partway is an error, not
/// the pages that did arrive. Passed off as the whole, those would queue
/// half an album as if it were all of it; as an error, the user sees it and
/// can try again.
#[tokio::test]
async fn an_error_on_a_later_page_discards_the_pages_already_fetched() {
    let fake = album_of(450).await;
    fake.state.lock().unwrap().browse_fault_from = Some(200);
    let err = match browse_album(&fake).await {
        Ok(got) => panic!("{} objects passed off as the whole folder", got.len()),
        Err(e) => e,
    };
    assert!(matches!(err, UpnpError::Fault { code: 501, .. }), "{err:?}");
    assert_eq!(fake.browse_windows(), windows(&[0, 200]));
}

#[tokio::test]
async fn a_server_that_reports_no_total_and_returns_short_pages_is_read_to_the_end() {
    let fake = album_of(450).await;
    {
        let mut s = fake.state.lock().unwrap();
        s.total_matches = Some(0);
        s.browse_max = NonZeroU32::new(100);
    }
    let got = browse_album(&fake).await.unwrap();
    assert_eq!(ids(&got), album_ids(450));
    assert_eq!(
        fake.browse_windows(),
        windows(&[0, 100, 200, 300, 400, 451])
    );
}

#[tokio::test]
async fn a_folder_without_a_total_stops_at_the_cap() {
    let fake = album_of(5100).await;
    {
        let mut s = fake.state.lock().unwrap();
        s.total_matches = Some(0);
        s.browse_max = NonZeroU32::new(150);
    }
    let got = browse_album(&fake).await.unwrap();
    assert_eq!(ids(&got), album_ids(5100)[..MAX_CHILDREN]);
    assert_eq!(fake.browse_windows().len(), 34, "no page past the cap");
}

#[tokio::test]
async fn a_server_that_ignores_the_starting_index_shows_its_first_page_once() {
    for total in [Some(0), None] {
        let fake = album_of(450).await;
        {
            let mut s = fake.state.lock().unwrap();
            s.total_matches = total;
            s.browse_ignores_start = true;
        }
        let got = browse_album(&fake).await.unwrap();
        assert_eq!(ids(&got), album_ids(450)[..PAGE as usize], "{total:?}");
        assert_eq!(fake.browse_windows(), windows(&[0, 200]), "{total:?}");
    }
}
