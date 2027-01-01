/* Async queues whose completion cannot reach the client. */
#define free_async_queue wine_free_async_queue
#include "../../../vendor/wine/server/async.c"
#undef free_async_queue

/* When no thread accepts the completion APC, async_terminate() stores the
 * result itself. That takes the async off the queue and drops the queue's
 * reference, which Wine's loop then writes through and drops again. */
void free_async_queue( struct async_queue *queue )
{
    struct async *async, *next;

    LIST_FOR_EACH_ENTRY_SAFE( async, next, &queue->queue, struct async, queue_entry )
    {
        grab_object( async );
        if (!async->completion) async->completion = fd_get_completion( async->fd, &async->comp_key );
        async->fd = NULL;
        async_terminate( async, STATUS_HANDLES_CLOSED );
        if (async->queue)
        {
            async->queue = NULL;
            release_object( async );
        }
        release_object( async );
    }
}
