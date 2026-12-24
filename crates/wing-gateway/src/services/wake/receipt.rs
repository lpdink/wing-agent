use std::{cell::RefCell, future::Future, sync::Arc};

use futures_util::future::BoxFuture;

use crate::{boundary::Result, session::wake_write::WakeWrite};

pub(crate) type DoneReceipt = BoxFuture<'static, Result<()>>;

struct Delivery {
    write: Arc<WakeWrite>,
    receipt: RefCell<Option<DoneReceipt>>,
}

tokio::task_local! {
    static DONE_RECEIPT: Delivery;
}

impl super::WakeService {
    pub(crate) fn expects_done_receipt() -> bool {
        DONE_RECEIPT.try_with(|_| ()).is_ok()
    }

    pub(crate) fn done_write() -> Option<Arc<WakeWrite>> {
        DONE_RECEIPT
            .try_with(|delivery| delivery.write.clone())
            .ok()
    }

    pub(crate) fn install_done_receipt(receipt: DoneReceipt) {
        DONE_RECEIPT.with(|slot| assert!(slot.receipt.replace(Some(receipt)).is_none()));
    }
}

pub(super) async fn receive(
    delivery: impl Future<Output = Result<()>>,
    write: Option<Arc<WakeWrite>>,
) -> Result<Option<DoneReceipt>> {
    let Some(write) = write else {
        delivery.await?;
        return Ok(None);
    };
    DONE_RECEIPT
        .scope(
            Delivery {
                write,
                receipt: RefCell::default(),
            },
            async {
                delivery.await?;
                Ok(DONE_RECEIPT.with(|slot| slot.receipt.take()))
            },
        )
        .await
}
