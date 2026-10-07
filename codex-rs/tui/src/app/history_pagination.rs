//! Load bounded history pages into the transcript before updating its owned or inline viewport.

use std::collections::HashMap;
use std::collections::HashSet;

use super::view_history::HistoryOutput;
use super::view_history::HistoryPrint;
use super::*;
use crate::app_server_session::HISTORY_ITEM_PAGE_LIMIT;
use crate::app_server_session::thread_items_page_params;
use crate::pager_overlay::TranscriptHistoryState;
use crate::thread_transcript::RawReasoningVisibility;
use crate::thread_transcript::TranscriptCells;
use crate::thread_transcript::thread_items_to_transcript_cells;
use crate::thread_transcript::thread_items_to_transcript_cells_with_sources;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ThreadItemsListResponse;

#[path = "history_completion.rs"]
mod completion;
#[path = "history_page_view.rs"]
mod page_view;

const SCROLLBACK_REFILL_MAX_WAIT: Duration = Duration::from_secs(5);

/// When projected history entries happened, keyed by [`history_times::key`].
type HistoryCellTimes = HashMap<usize, chrono::DateTime<chrono::Local>>;

impl App {
    /// Start one bounded page request shared by scrollback refill and the transcript overlay.
    pub(crate) fn request_older_history_page(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> bool {
        app_server.stage_preloaded_items(thread_id);
        if self.resume_parked_history(app_server, thread_id) {
            return true;
        }
        let Some(cursor) = app_server.begin_older_history_page(thread_id) else {
            return false;
        };
        tracing::debug!(
            %thread_id,
            %cursor,
            overlay = self.overlay.is_some(),
            "loading older transcript history page"
        );
        let key = app_server.backend_id().thread(thread_id);
        let request_id = app_server.next_request_id();
        let request_handle = app_server.request_handle();
        let app_event_tx = self.backend_completion_sender(key.backend_id);
        tokio::spawn(async move {
            let result = request_handle
                .request_typed::<ThreadItemsListResponse>(ClientRequest::ThreadItemsList {
                    request_id,
                    params: thread_items_page_params(
                        thread_id,
                        /*turn_id*/ None,
                        Some(cursor.clone()),
                        HISTORY_ITEM_PAGE_LIMIT,
                    ),
                })
                .await
                .map_err(|err| err.to_string());
            app_event_tx.send(AppEvent::OlderThreadHistoryLoaded {
                key,
                cursor,
                result,
            });
        });
        true
    }

    pub(super) fn resume_visible_history(
        &mut self,
        server: &mut AppServerSession,
        focused: ThreadId,
    ) {
        self.resume_parked_history(server, focused);
        if let Some(peer) = self
            .active_side_parent_thread_id()
            .or_else(|| self.side_thread_for_parent(focused))
        {
            self.resume_parked_history(server, peer);
        }
    }

    fn resume_parked_history(&mut self, server: &mut AppServerSession, id: ThreadId) -> bool {
        let Some((cursor, result)) = server.take_deferred_history_page(id) else {
            return false;
        };
        let key = server.backend_id().thread(id);
        self.backend_completion_sender(key.backend_id)
            .send(AppEvent::OlderThreadHistoryLoaded {
                key,
                cursor,
                result,
            });
        true
    }

    pub(super) async fn handle_older_history_page(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        cursor: &str,
        result: Result<ThreadItemsListResponse, String>,
    ) -> Result<()> {
        if !app_server.is_older_history_page_pending(thread_id, cursor) {
            return Ok(());
        }
        let key = app_server.backend_id().thread(thread_id);
        let foreign = key.backend_id != self.selected_backend_id();
        // The connection mailbox can overtake local resets and their replayed rows.
        let parked = self.thread_views.current_key() != Some(key);
        let replaying = !parked
            && (self.pending_thread_switch_resets != 0
                || self.initial_history_replay_buffer.is_some());
        let waiting_side = foreign && self.threads.live_side_channel(key).is_some();
        let retained = self
            .thread_views
            .get(key)
            .is_some_and(|view| view.parked.is_some());
        if replaying || waiting_side || retained {
            app_server.defer_history_page(thread_id, result);
            return Ok(());
        }
        if foreign
            || self.view_for_thread(thread_id).is_none()
            || (!parked && tui.is_owned_screen() && !self.scrollback_has_older_history)
        {
            app_server.cancel_older_history_page(thread_id, cursor);
            return Ok(());
        }
        let page = result.map_err(|err| color_eyre::eyre::eyre!(err))?;
        let Some(store) = self
            .threads
            .thread_event_channels
            .get(&thread_id)
            .map(|channel| Arc::clone(&channel.store))
        else {
            app_server.cancel_older_history_page(thread_id, cursor);
            return Ok(());
        };
        // Fetch without holding the store, then apply the page to the stored turns in place.
        // Copying every loaded turn per page made each page slower than the last.
        // Itemless turns whose notices are already on screen must not be projected again.
        let (known_turn_ids, rendered) = {
            use codex_app_server_protocol::TurnItemsView;
            let store = store.lock().await;
            let rendered = store
                .turns
                .iter()
                .filter(|turn| turn.items.is_empty() && turn.items_view != TurnItemsView::NotLoaded)
                .map(|turn| turn.id.clone())
                .collect::<HashSet<_>>();
            (
                store.turns.iter().map(|turn| turn.id.clone()).collect(),
                rendered,
            )
        };
        let page = app_server
            .fetch_older_history_page(thread_id, cursor, page, known_turn_ids)
            .await?;
        let mut store = store.lock().await;
        let cwd = store
            .session
            .as_ref()
            .map(|session| session.cwd.to_path_buf())
            .unwrap_or_else(|| self.config.cwd.to_path_buf());
        let loaded_turns = store.turns.len();
        let items = page.apply(&mut store.turns)?;
        let turns = &store.turns;
        let mut page_turns =
            leading_page_turns(turns, &items).max(turns.len().saturating_sub(loaded_turns));
        // Itemless turns after the page's items can carry notices this page settled.
        while turns
            .get(page_turns)
            .is_some_and(|turn| turn.items.is_empty())
        {
            page_turns += 1;
        }
        // Only project newly loaded notices. The store retains its existing loaded markers.
        let mut projected_turns = turns[..page_turns].to_vec();
        for turn in &mut projected_turns {
            if rendered.contains(&turn.id) {
                // Interleaved items can arrive after this notice was shown.
                turn.error = None;
                turn.items_view = codex_app_server_protocol::TurnItemsView::NotLoaded;
            }
        }
        let hidden_item_ids = hidden_review_item_ids_through(turns, page_turns);
        let visibility = if self.config.show_raw_agent_reasoning {
            RawReasoningVisibility::Visible
        } else {
            RawReasoningVisibility::Hidden
        };
        let width = tui.terminal.last_known_screen_size.width;
        // Only prompts that were already rendered can need removal.
        let page_item_ids = items
            .iter()
            .map(|(turn_id, item)| (turn_id.as_str(), item.id()))
            .collect::<HashSet<_>>();
        let revealed_item_ids = hidden_item_ids
            .iter()
            .copied()
            .filter(|id| !page_item_ids.contains(id))
            .collect::<HashSet<_>>();
        self.remove_hidden_review_cells(
            tui,
            turns,
            &revealed_item_ids,
            thread_id,
            &cwd,
            visibility,
        );
        let split_turn = items
            .last()
            .and_then(|(turn_id, last)| {
                turns[..page_turns].iter().find(|turn| {
                    turn.id == *turn_id
                        && matches!(turn.status, TurnStatus::Completed | TurnStatus::Interrupted)
                        && turn.items.last().is_some_and(|item| item.id() != last.id())
                })
            })
            .filter(|_| self.local_settings.transcript_mode.is_owned());
        let split_insertion = self
            .view_for_thread(thread_id)
            .and_then(|target| split_image_insertion(&target.transcript_cells, split_turn));
        let (mut cells, split_images, times) = self.project_older_history_cells(
            items,
            &projected_turns,
            &hidden_item_ids,
            thread_id,
            &cwd,
            visibility,
            split_insertion.is_some(),
            app_server.pages_on_demand(Some(thread_id)),
            |turn_id, item_id| app_server.history_item_time(thread_id, turn_id, item_id),
        );
        for cell in &mut cells {
            if let Some(cell) = Arc::get_mut(cell) {
                self.prepare_collab_history(app_server, cell);
            }
        }
        let has_older = app_server.has_older_history(thread_id);
        if let Some((target, overlay)) = self.history_page_target(thread_id) {
            // Recorded times keep weak references, which would stop the cells from being
            // updated in place above, so they are recorded once the cells are final.
            for cell in cells.iter().chain(&split_images) {
                if let Some(at) = times.get(&history_times::key(cell)) {
                    target.history_times.record(cell, *at);
                }
            }
            if target.insert_older_page(
                overlay,
                cells,
                split_images,
                split_insertion,
                turns,
                has_older,
            ) && !parked
            {
                self.close_transcript_overlay(tui);
            }
        }
        drop(store);

        if parked || tui.is_owned_screen() {
            self.finish_owned_history_page(tui, app_server, thread_id);
            return Ok(());
        }
        self.finish_inline_history_page(tui, app_server, thread_id, width);
        Ok(())
    }

    pub(super) fn fail_older_history_page(&mut self, tui: &tui::Tui, thread_id: ThreadId) {
        let Some((target, overlay)) = self.history_page_target(thread_id) else {
            return;
        };
        target.transcript_view.history = TranscriptHistoryState::Failed;
        if target.transcript_reflow.refill_deadline.is_some() {
            target.transcript_reflow.schedule_immediate();
        }
        if let Some(Overlay::Transcript(overlay)) = overlay {
            overlay.set_history_state(TranscriptHistoryState::Failed);
        }
        tui.frame_requester().schedule_frame();
    }

    /// Project each terminal row on the page containing the end of its turn.
    ///
    /// Also returns when each projected entry happened, keyed by [`history_times::key`]: the
    /// time of the item that started it (`item_time_ms`), or its turn's start.
    #[allow(
        clippy::too_many_arguments,
        reason = "Projection needs the thread context, item times, and whether its split turn has a rendered end."
    )]
    fn project_older_history_cells(
        &mut self,
        mut items: Vec<(String, ThreadItemPayload)>,
        turns: &[Turn],
        hidden_item_ids: &HashSet<(&str, &str)>,
        thread_id: ThreadId,
        cwd: &std::path::Path,
        visibility: RawReasoningVisibility,
        relocate_split_images: bool,
        preloaded: bool,
        item_time_ms: impl Fn(&str, &str) -> Option<i64>,
    ) -> (TranscriptCells, TranscriptCells, HistoryCellTimes) {
        let mut unfinished = HashSet::new();
        if matches!(self.app_server_target, AppServerTarget::Cloud)
            && let Some(thread) = self.view_for_thread_mut(thread_id)
            && thread.chat_widget.thread_id() == Some(thread_id)
        {
            // A live cell can outlast its notification. Keep the row in the store,
            // but don't prepend it again when paging across the recovery window.
            items.retain(|(turn, item)| {
                !thread.chat_widget.has_rendered_cloud_text(turn, item.id())
            });
            for (turn_id, item) in items.iter().rev().filter(|(turn, item)| {
                matches!(item, ThreadItemPayload::AgentMessage { .. })
                    && !hidden_item_ids.contains(&(turn.as_str(), item.id()))
            }) {
                if let Some(turn) = turns.iter().find(|turn| turn.id == *turn_id)
                    && let Some(entry) = turn.items.iter().find(|entry| entry.id() == item.id())
                    && let Some(key) =
                        thread
                            .chat_widget
                            .remember_older_cloud_reply(turn_id, entry, &turn.status)
                {
                    unfinished.insert(key);
                }
            }
        }
        if items.is_empty() && !preloaded {
            return Default::default();
        }
        let turn_starts = turns
            .iter()
            .filter_map(|turn| {
                let started_at = history_times::local_time(turn.started_at?)?;
                Some((turn.id.as_str(), started_at))
            })
            .collect::<HashMap<_, _>>();
        let mut times = HistoryCellTimes::new();
        let mut cells = Vec::new();
        let mut split_images = Vec::new();
        let project = |items: &[(String, ThreadItemPayload)],
                       config: &Config,
                       times: &mut HistoryCellTimes| {
            let (projected, sources) = thread_items_to_transcript_cells_with_sources(
                Some(thread_id),
                cwd,
                items.iter().map(|(_, item)| item.clone()),
                visibility,
                Some(config),
            );
            // Date each entry by the item that started it, or by its turn's start.
            for (cell, source) in projected.iter().zip(sources) {
                let (turn_id, item) = &items[source];
                if let Some(at) = item_time_ms(turn_id, item.id())
                    .and_then(history_times::local_time_ms)
                    .or_else(|| turn_starts.get(turn_id.as_str()).copied())
                {
                    times.insert(history_times::key(cell), at);
                }
            }
            projected
        };
        for (range, turn_end) in completion::group_turn_items(&items, turns) {
            let start = cells.len();
            // Internal prompts stay invisible, but still separate adjacent tool groups.
            for visible in items[range]
                .split(|(turn_id, item)| hidden_item_ids.contains(&(turn_id.as_str(), item.id())))
            {
                for chunk in visible.split_inclusive(|(turn, item)| {
                    unfinished.contains(&(turn.clone(), item.id().to_owned()))
                }) {
                    let anchor = chunk.last().and_then(|(turn, item)| {
                        let key = (turn.clone(), item.id().to_owned());
                        unfinished.get(&key).cloned()
                    });
                    let split = chunk.len() - usize::from(anchor.is_some());
                    cells.extend(project(&chunk[..split], &self.config, &mut times));
                    if let Some(key) = anchor {
                        let mut cell = project(&chunk[split..], &self.config, &mut times)
                            .into_iter()
                            .next()
                            .unwrap_or_else(|| {
                                Arc::new(history_cell::PendingAgentMessageCell(key.clone()))
                            });
                        if let Some(markdown) = Arc::get_mut(&mut cell).and_then(|cell| {
                            cell.as_any_mut()
                                .downcast_mut::<history_cell::AgentMarkdownCell>()
                        }) {
                            markdown.interrupted_item = Some(key);
                            markdown.completed_item_id = None;
                        }
                        cells.push(cell);
                    }
                }
            }
            let Some(turn) = turn_end else {
                if relocate_split_images {
                    split_images.extend(
                        cells.extract_if(start.., |cell| generated_image(cell.as_ref()).is_some()),
                    );
                }
                continue;
            };
            if self.local_settings.transcript_mode.is_owned()
                && turn.status != TurnStatus::InProgress
            {
                cells[start..].sort_by_key(|cell| generated_image(cell.as_ref()).is_some());
            }
            if turn.status == TurnStatus::Interrupted
                && (!preloaded
                    || turn.items_view != codex_app_server_protocol::TurnItemsView::NotLoaded)
                && !self.threads.side_threads.contains_key(&thread_id)
            {
                cells.push(Arc::new(history_cell::InterruptionNotice(Some(
                    turn.id.clone(),
                ))));
            }
            if preloaded && let Some(error) = &turn.error {
                cells.push(if crate::chatwidget::is_bio_policy_error(&error.message) {
                    Arc::new(history_cell::new_safety_access_block_event())
                } else {
                    Arc::new(history_cell::new_error_event(error.message.clone()))
                });
            }
            if turn.status == TurnStatus::Completed
                && let Some(completion) = self.view_for_thread_mut(thread_id).and_then(|target| {
                    target
                        .chat_widget
                        .completion_cell(turn, Some(ReplayKind::ResumeInitialMessages))
                })
            {
                let completion: Arc<dyn HistoryCell> = Arc::new(completion);
                if let Some(completed_at) = turn
                    .completed_at
                    .or(turn.started_at)
                    .and_then(history_times::local_time)
                {
                    times.insert(history_times::key(&completion), completed_at);
                }
                cells.push(completion);
            }
        }
        for cell in cells
            .iter_mut()
            .chain(&mut split_images)
            .filter_map(Arc::get_mut)
        {
            self.link_viewed_image(cell, self.app_server_target.thread_params_mode());
        }
        (cells, split_images, times)
    }

    pub(super) fn insert_recovered_history_cell(
        &mut self,
        tui: &mut tui::Tui,
        cell: Box<dyn HistoryCell>,
        order: &crate::thread_transcript::RecoveryOrder,
    ) {
        self.update_history(tui, |view, output| {
            view.insert_recovered_history_cell(output, cell, order);
        });
    }
}

impl ThreadView {
    /// Splice an interior gap like an older page. Native terminals cannot rewrite
    /// printed rows without erasing shell scrollback, so only print new tail rows.
    pub(super) fn insert_recovered_history_cell(
        &mut self,
        output: &mut HistoryOutput<'_>,
        cell: Box<dyn HistoryCell>,
        order: &crate::thread_transcript::RecoveryOrder,
    ) {
        let position = order.position(cell.as_ref());
        let Some(index) = self
            .transcript_cells
            .iter()
            .position(|row| order.position(row.as_ref()) > position)
        else {
            self.insert_history_cell(output, cell);
            return;
        };
        let cell: Arc<dyn HistoryCell> = cell.into();
        if output.native_width.is_some() {
            let next = self.transcript_cells[index..]
                .iter()
                .find(|row| !row.as_any().is::<history_cell::PendingAgentMessageCell>());
            if next.is_none_or(|row| order.position(row.as_ref()) == Some(order.last_end)) {
                if !self.native_history.insert(&cell) {
                    output.print = Some(HistoryPrint::Cell(Arc::clone(&cell)));
                }
            } else if order.native_notice.set(()).is_ok() {
                output.print = Some(HistoryPrint::TranscriptHint);
            }
        }
        let cells = vec![cell];
        use crate::app_backtrack::user_count;
        let selection = &mut self.backtrack.nth_user_message;
        if self.backtrack.overlay_preview_active
            && user_count(&self.transcript_cells[..index]) <= *selection
        {
            *selection = selection.saturating_add(user_count(&cells));
        }
        if let Some(Overlay::Transcript(overlay)) = output.overlay.as_deref_mut() {
            overlay.insert_history_page(index, cells.clone());
        }
        self.transcript_cells.splice(index..index, cells);
        self.transcript_view
            .history_loaded(&self.transcript_cells, index..index + 1);
        output.refresh_backtrack =
            self.backtrack.overlay_preview_active && output.overlay.is_none();
        output.redraw = true;
    }
}

impl App {
    pub(super) fn insert_transcript_hint(&mut self, tui: &mut tui::Tui) {
        let width = tui.terminal.last_known_screen_size.width;
        let mut lines = Vec::new();
        self.prepend_transcript_hint(&mut lines, width);
        self.insert_rendered_history_lines(tui, lines);
    }

    /// Continue explicit history traversal without rewriting native scrollback.
    fn finish_owned_history_page(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) {
        let focused = self.current_displayed_thread_id() == Some(thread_id);
        let browsing = focused && self.browsing_needs_history();
        let has_older = app_server.has_older_history(thread_id);
        let Some(target) = self.view_for_thread_mut(thread_id) else {
            return;
        };
        let view = &mut target.transcript_view;
        let continue_to_start = view.history == TranscriptHistoryState::LoadingBeginning;
        view.history = if has_older {
            TranscriptHistoryState::Partial
        } else {
            TranscriptHistoryState::Complete
        };
        if continue_to_start && !has_older {
            view.finish_jump_to_beginning(&target.transcript_cells);
        }
        if has_older
            && (continue_to_start || browsing || (focused && self.transcript_needs_history()))
            && self.request_older_history_page(app_server, thread_id)
            && let Some(target) = self.view_for_thread_mut(thread_id)
        {
            target.transcript_view.history = if continue_to_start {
                TranscriptHistoryState::LoadingBeginning
            } else {
                TranscriptHistoryState::LoadingOlder
            };
        }
        tui.frame_requester().schedule_frame();
    }

    /// Update the overlay per page and batch native scrollback replays.
    fn finish_inline_history_page(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        width: u16,
    ) {
        let mut continue_to_start = false;
        if let Some(Overlay::Transcript(overlay)) = self.overlay.as_mut() {
            let previous_state = overlay.set_history_state(
                if self.thread_views.current().scrollback_has_older_history {
                    TranscriptHistoryState::Partial
                } else {
                    TranscriptHistoryState::Complete
                },
            );
            continue_to_start = previous_state == TranscriptHistoryState::LoadingBeginning
                && self.scrollback_has_older_history;
            // Finish a deferred refill if the overlay opened between pages.
            if self.transcript_reflow.refill_deadline.take().is_some() {
                self.schedule_immediate_resize_reflow(tui);
            }
        } else {
            let wrap_width = self.chat_widget.history_wrap_width(width);
            let rendered_rows = self
                .render_transcript_lines_for_reflow(wrap_width)
                .lines
                .len();
            if !app_server.pages_on_demand(Some(thread_id))
                && self.scrollback_history_needs_top_up(rendered_rows)
                && self.request_older_history_page(app_server, thread_id)
            {
                // Bound the wait from the first buffered page, even if later requests stall.
                if self.transcript_reflow.refill_deadline.is_none() {
                    self.transcript_reflow.refill_deadline =
                        Some(Instant::now() + SCROLLBACK_REFILL_MAX_WAIT);
                    tui.frame_requester()
                        .schedule_frame_in(SCROLLBACK_REFILL_MAX_WAIT);
                }
                return;
            }
            self.transcript_reflow.refill_deadline = None;
            self.schedule_immediate_resize_reflow(tui);
        }
        if continue_to_start
            && self.request_older_history_page(app_server, thread_id)
            && let Some(Overlay::Transcript(overlay)) = self.overlay.as_mut()
        {
            overlay.set_history_state(TranscriptHistoryState::LoadingBeginning);
        }
        tui.frame_requester().schedule_frame();
    }
}

fn generated_image(cell: &dyn HistoryCell) -> Option<&history_cell::ImageGenerationHistoryCell> {
    cell.as_any()
        .downcast_ref::<history_cell::ImageGenerationHistoryCell>()
        .filter(|image| image.is_turn_output())
}

/// The first page can contain the answer while an older page contains its image.
fn split_image_insertion(
    existing: &[Arc<dyn HistoryCell>],
    split_turn: Option<&Turn>,
) -> Option<usize> {
    let turn = split_turn?;
    let end = existing.iter().position(|cell| {
        let cell = cell.as_any();
        cell.downcast_ref::<history_cell::FinalMessageSeparator>()
            .is_some_and(|cell| cell.turn_id.as_deref() == Some(turn.id.as_str()))
            || cell
                .downcast_ref::<history_cell::InterruptionNotice>()
                .is_some_and(|cell| cell.0.as_deref() == Some(turn.id.as_str()))
    })?;
    Some(
        existing[..end]
            .iter()
            .rposition(|cell| generated_image(cell.as_ref()).is_none())
            .map_or(0, |index| index + 1),
    )
}

/// Count the leading turns holding a page's items; older pages only reach the oldest turns.
fn leading_page_turns(turns: &[Turn], items: &[(String, ThreadItemPayload)]) -> usize {
    let mut remaining = items
        .iter()
        .map(|(turn_id, _)| turn_id.as_str())
        .collect::<HashSet<_>>();
    let mut end = 0;
    for (index, turn) in turns.iter().enumerate() {
        if remaining.is_empty() {
            break;
        }
        if remaining.remove(turn.id.as_str()) {
            end = index + 1;
        }
    }
    end
}

/// Classify internal review prompts across page boundaries before rendering any older items.
pub(super) fn hidden_review_item_ids(turns: &[Turn]) -> HashSet<(&str, &str)> {
    hidden_review_item_ids_through(turns, turns.len())
}

/// Like [`hidden_review_item_ids`], for a page that loaded the first `page_turns` turns.
///
/// Classification flows forward from the oldest turn. Past the first `page_turns` turns and the
/// one after them, later turns keep their classification unless a review continues into them,
/// so the scan stops there instead of revisiting the whole loaded thread for every page.
fn hidden_review_item_ids_through(turns: &[Turn], page_turns: usize) -> HashSet<(&str, &str)> {
    let mut hidden = HashSet::new();
    let mut review_mode = false;
    for (index, turn) in turns.iter().enumerate() {
        if index > page_turns && !review_mode {
            break;
        }
        let hidden_nested_review_turn = index
            .checked_sub(/*rhs*/ 1)
            .and_then(|previous| turns.get(previous))
            .is_some_and(|previous| {
                crate::app_backtrack::is_hidden_nested_review_turn(previous, turn)
            });
        for item in &turn.items {
            match &item.payload {
                ThreadItemPayload::EnteredReviewMode { .. } => review_mode = true,
                ThreadItemPayload::ExitedReviewMode { .. } => review_mode = false,
                ThreadItemPayload::UserMessage { .. }
                    if review_mode || hidden_nested_review_turn =>
                {
                    hidden.insert((turn.id.as_str(), item.id()));
                }
                _ => {}
            }
        }
    }
    hidden
}

/// Preserve events received while the request was in flight and deduplicate overlapping pages.
pub(super) fn merge_older_turns(current_turns: &mut Vec<Turn>, mut older_turns: Vec<Turn>) {
    older_turns.retain_mut(|turn| {
        let Some(current) = current_turns
            .iter_mut()
            .find(|current| current.id == turn.id)
        else {
            return true;
        };
        let items = std::mem::take(&mut turn.items)
            .into_iter()
            .filter(|item| !current.items.iter().any(|known| known.id() == item.id()))
            .collect::<Vec<_>>();
        if current.items_view == codex_app_server_protocol::TurnItemsView::NotLoaded {
            current.items_view = turn.items_view;
        }
        current.items.splice(0..0, items);
        false
    });
    current_turns.splice(0..0, older_turns);
}

#[cfg(test)]
#[path = "history_pagination_tests.rs"]
mod tests;
