use std::{cell::RefCell, future::Future};

use futures_util::future::BoxFuture;

use crate::boundary::Result;

pub(crate) type DoneReceipt = BoxFuture<'static, Result<()>>;

tokio::task_local! {
    static DONE_RECEIPT: RefCell<Option<DoneReceipt>>;
}

impl super::WakeService {
    pub(crate) fn expects_done_receipt() -> bool {
        DONE_RECEIPT.try_with(|_| ()).is_ok()
    }

    pub(crate) fn install_done_receipt(receipt: DoneReceipt) {
        DONE_RECEIPT.with(|slot| assert!(slot.replace(Some(receipt)).is_none()));
    }
}

pub(super) async fn receive(
    delivery: impl Future<Output = Result<()>>,
    confirm_done: bool,
) -> Result<Option<DoneReceipt>> {
    if !confirm_done {
        delivery.await?;
        return Ok(None);
    }
    DONE_RECEIPT
        .scope(RefCell::default(), async {
            delivery.await?;
            Ok(DONE_RECEIPT.with(RefCell::take))
        })
        .await
}
