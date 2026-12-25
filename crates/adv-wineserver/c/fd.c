/* File classification and server-owned shared cursors. */
#ifdef __APPLE__
#include <limits.h>
#include <string.h>

/* Both realpath calls in Wine's fd.c name an already open fd. The kernel
 * can confirm a canonical spelling without walking every parent again. */
static char *fd_realpath( int unix_fd, const char *path, char *resolved )
{
    char name[PATH_MAX];
    if (!resolved && path[0] == '/' && !fcntl( unix_fd, F_GETPATH, name ) && !strcmp( name, path ))
        return strdup( name );
    return hitode_realpath( path, resolved );
}

#undef realpath
#define realpath(path, resolved) fd_realpath( fd->unix_fd, path, resolved )
#endif

struct object_ops;
void *alloc_object( const struct object_ops *ops );
static void *alloc_with_position( const struct object_ops *ops );
#define alloc_object alloc_with_position
#include "../../../vendor/wine/server/fd.c"
#undef alloc_object

/* The cursor belongs to the server fd, including handles whose clients have
 * not admitted a descriptor yet. Wine's allocation and destruction own it. */
struct positioned_fd
{
    struct fd fd;
    void *position;
    void (*release_position)(void *);
};

static void destroy_with_position( struct object *obj )
{
    struct positioned_fd *fd = (struct positioned_fd *)obj;
    fd_destroy( obj );
    if (fd->position) fd->release_position( fd->position );
}

static void *alloc_with_position( const struct object_ops *ops )
{
    static struct object_ops positioned_ops;
    struct positioned_fd *fd;
    if (ops != &fd_ops) return alloc_object( ops );
    if (!positioned_ops.size)
    {
        positioned_ops = fd_ops;
        positioned_ops.size = sizeof(*fd);
        positioned_ops.destroy = destroy_with_position;
    }
    if ((fd = alloc_object( &positioned_ops ))) fd->position = NULL;
    return fd;
}

/* While the server is suspended, only look up ordinary table entries.
 * Wine resolves pseudo-handles through the current server thread. */
static struct fd *cacheable_file_fd( struct process *process, unsigned int handle )
{
    struct file *file;
    struct fd *fd;

    if (handle & 0x80000003u) return NULL;
    if (!(file = get_file_obj( process, handle, 0 ))) return NULL;
    fd = get_obj_fd( (struct object *)file );
    release_object( file );
    if (fd->cacheable && fd->unix_fd != -1 && fd->fd_ops->get_fd_type( fd ) == FD_TYPE_FILE)
        return fd;
    release_object( fd );
    return NULL;
}

void *hitode_server_file_position( unsigned int tid, unsigned int handle, int regular_only,
                                  void *(*create)(int64_t), void (*release)(void *) )
{
    unsigned int saved_global = global_error, saved_error = get_error();
    struct thread *thread = get_thread_from_id( tid );
    struct fd *fd;
    void *position = NULL;
    if (thread)
    {
        fd = regular_only ? cacheable_file_fd( thread->process, handle )
                          : get_handle_fd_obj( thread->process, handle, 0 );
        if (fd)
        {
            struct positioned_fd *shared = (struct positioned_fd *)fd;
            if (!shared->position)
            {
                int64_t offset = fd->fd_ops->get_fd_type( fd ) == FD_TYPE_FILE
                    ? lseek( fd->unix_fd, 0, SEEK_CUR ) : 0;
                shared->position = create( offset );
                shared->release_position = release;
            }
            position = shared->position;
            release_object( fd );
        }
        release_object( thread );
    }
    global_error = saved_global;
    if (current) current->error = saved_error;
    return position;
}

/* get_handle_fd for a cacheable disk file. A local duplicate has the same
 * open file description as an SCM_RIGHTS transfer and needs no channel map. */
int hitode_server_duplicate_file( unsigned int tid, unsigned int handle,
                                  unsigned int *access, unsigned int *options )
{
    unsigned int saved_global = global_error, saved_error = get_error();
    struct thread *thread = get_thread_from_id( tid );
    struct fd *fd;
    int copy = -1;
    if (thread)
    {
        if ((fd = cacheable_file_fd( thread->process, handle )))
        {
            *access = get_handle_access( thread->process, handle );
            *options = fd->options;
            copy = dup( fd->unix_fd );
            release_object( fd );
        }
        release_object( thread );
    }
    global_error = saved_global;
    if (current) current->error = saved_error;
    return copy;
}

int hitode_server_file_kind( unsigned int tid, unsigned int handle )
{
    unsigned int saved_global = global_error, saved_error = get_error();
    struct thread *thread = get_thread_from_id( tid );
    struct fd *fd;
    int kind = FD_TYPE_INVALID;
    if (thread)
    {
        if ((fd = get_handle_fd_obj( thread->process, handle, 0 )))
        {
            kind = fd->fd_ops->get_fd_type( fd );
            release_object( fd );
        }
        release_object( thread );
    }
    global_error = saved_global;
    if (current) current->error = saved_error;
    return kind;
}
