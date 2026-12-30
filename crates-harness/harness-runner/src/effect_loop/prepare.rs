//! Hold model requests as data through the verified handoff. A run that
//! needs only Lua, local catalog observations or tools can stay broker-free.

use std::future::poll_fn;
use std::panic::AssertUnwindSafe;
use std::pin::{Pin, pin};
use std::task::Poll;

use futures_util::future::{Either, select};
use runvil_engine::effect::{Effect, EffectAnswer, EffectId, PackToolSets};
use runvil_engine::ids::Provenance;
use runvil_types::{Error, ErrorCode, ToolDescriptor};

use super::{Driver, Flight, FlightKind, Flights, panic_message};
use crate::LiveServices;

impl Flights {
    pub(super) fn first_pending(&self) -> Option<EffectId> {
        self.slots
            .iter()
            .find_map(|(&id, slot)| matches!(slot.kind, FlightKind::Pending(_)).then_some(id))
    }

    fn first_pending_render(&self) -> Option<EffectId> {
        self.slots.iter().find_map(|(&id, slot)| {
            matches!(
                &slot.kind,
                FlightKind::Pending(effect) if matches!(effect.as_ref(), Effect::Render { .. })
            )
            .then_some(id)
        })
    }
}

impl Driver<'_> {
    pub(super) fn admit_live(&mut self, id: EffectId, provenance: Provenance, effect: Effect) {
        if self.models.ready().is_none()
            && matches!(effect, Effect::Chat { .. } | Effect::Render { .. })
        {
            self.flights.slots.insert(
                id,
                Flight {
                    provenance,
                    survives_stop: false,
                    kind: FlightKind::Pending(Box::new(effect)),
                },
            );
        } else {
            self.perform_live(id, provenance, effect);
        }
    }

    /// Run the first render's permission check before discovery. A denied
    /// render has its own recorded answer and never needs a model.
    fn guard_first_render(&mut self, id: EffectId) -> Result<(), Error> {
        if self.guarded != Some(id)
            && let Some(services) = self.log.setup.tool_services()
            && let FlightKind::Pending(effect) = &self.flights.slots[&id].kind
            && let Effect::Render { offered, .. } = effect.as_ref()
        {
            check_render(id, services.as_ref(), offered)?;
            self.guarded = Some(id);
        }
        Ok(())
    }

    /// Interrupting preparation leaves the request in the same stop and
    /// withdrawal group. The ordinary wait handles the signal before dispatch.
    pub(super) async fn prepare_models(&mut self) -> Result<(), Error> {
        let control = self.control;
        if control.cancel.is_canceled() || control.stop.is_raised() {
            return Ok(());
        }
        if let Some(render_id) = self.flights.first_pending_render()
            && let Err(error) = self.guard_first_render(render_id)
        {
            let Some(slot) = self.flights.slots.remove(&render_id) else {
                unreachable!()
            };
            self.flights.start(
                render_id,
                slot.provenance,
                false,
                Box::pin(std::future::ready(EffectAnswer::RenderFailed(error))),
            );
            return Ok(());
        }
        let mut canceled = control.cancel.canceled();
        let interrupt = pin!(poll_fn(|cx| {
            if Pin::new(&mut canceled).poll(cx).is_ready()
                || control.stop.poll_raised(cx).is_ready()
            {
                return Poll::Ready(());
            }
            if let Poll::Ready(texts) = control.sends.poll_sent(cx) {
                control.sends.prepend(texts);
                return Poll::Ready(());
            }
            Poll::Pending
        }));
        let result = {
            let prepare = pin!(self.models.prepare(self.log.setup, &control.cancel));
            match select(interrupt, prepare).await {
                Either::Left(_) => return Ok(()),
                Either::Right((result, _)) => result,
            }
        };
        // A broker or catalog callback may have canceled in the very poll
        // that returned its result. The canceled run still owes its drops.
        if control.cancel.is_canceled() {
            return Ok(());
        }
        result?;
        let pending = self
            .flights
            .slots
            .extract_if(.., |_, slot| matches!(slot.kind, FlightKind::Pending(_)))
            .collect::<Vec<_>>();
        for (id, slot) in pending {
            let FlightKind::Pending(effect) = slot.kind else {
                unreachable!()
            };
            self.perform_live(id, slot.provenance, *effect);
        }
        Ok(())
    }
}

pub(super) fn check_render(
    id: EffectId,
    services: &dyn LiveServices,
    offered: &[PackToolSets<ToolDescriptor>],
) -> Result<(), Error> {
    let ids = offered
        .iter()
        .filter(|sets| !sets.static_set.is_empty() || !sets.dynamic_set.is_empty())
        .map(|sets| sets.pack.clone())
        .collect::<Vec<_>>();
    std::panic::catch_unwind(AssertUnwindSafe(|| services.prepare_render(&ids)))
        .unwrap_or_else(|panic| {
            tracing::error!(effect = %id, panic = panic_message(&*panic), "render preparation panicked");
            Err(Error::from_text(ErrorCode::Internal, "render preparation panicked"))
        })
}
