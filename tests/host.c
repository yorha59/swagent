/* Host-only libnx ABI doubles. Not compiled into the NSP. */
#include <sys/types.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <netdb.h>
#include <netinet/in.h>
#include <fcntl.h>
#include <unistd.h>
#include <stdint.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <assert.h>
#include <stdatomic.h>
#include <pthread.h>
/* Audit every host shim and Rust close/shutdown, including direct calls. */
static atomic_int audit_count;
static struct {atomic_int op,fd; atomic_uint_fast64_t tid;} audit[65536];
static void audit_op(int op,int fd){int i=atomic_fetch_add(&audit_count,1);if(i<65536){atomic_store(&audit[i].op,op);atomic_store(&audit[i].fd,fd);atomic_store(&audit[i].tid,(uint64_t)(uintptr_t)pthread_self());}}
int host_close(int fd){audit_op(1,fd);return close(fd);}
int host_shutdown(int fd,int how){audit_op(2,fd);return shutdown(fd,how);}
int host_audit_count(void){return atomic_load(&audit_count);}
uint64_t host_audit_field(int i,int field){return field==0?(uint64_t)atomic_load(&audit[i].op):field==1?(uint64_t)atomic_load(&audit[i].fd):atomic_load(&audit[i].tid);}
#define close host_close
#define shutdown host_shutdown
/* Same registry-only close semantics as production; raw close stays available
 * for files, pre-registration failures and heartbeat's exclusive sockets. */
static pthread_mutex_t listener_lock = PTHREAD_MUTEX_INITIALIZER;
static int active_sockets[32];
static _Thread_local int listener_fd=-1;
int sa_stopping(void);
static int track_socket(int fd) {
    if (fd < 0) return fd;
    pthread_mutex_lock(&listener_lock);
    if (!sa_stopping()) for (unsigned i=0;i<32;i++) if (!active_sockets[i]) {
        active_sockets[i]=fd+1;
        pthread_mutex_unlock(&listener_lock);
        return fd;
    }
    close(fd);
    pthread_mutex_unlock(&listener_lock);
    errno=ECANCELED;
    return -1;
}
int sa_close(int fd) {
    pthread_mutex_lock(&listener_lock);
    int result=0;
    for (unsigned i=0;i<32;i++) if (active_sockets[i]==fd+1) {
        active_sockets[i]=0;
        result=close(fd);
        break;
    }
    pthread_mutex_unlock(&listener_lock);
    return result;
}
int sa_heartbeat_close(int fd) { return close(fd); }
static _Thread_local int virtual_clock;
static _Thread_local uint64_t virtual_ms,listen_times[1024];
static _Thread_local int listen_times_count;
uint64_t host_listen_time(int i){return listen_times[i];}
static _Thread_local void (*sleep_hook)(void);
void host_virtual_clock(int enabled){virtual_clock=enabled;virtual_ms=0;if(enabled)listen_times_count=0;}
void host_sleep_hook(void (*hook)(void)){sleep_hook=hook;}
uint64_t host_virtual_ms(void){return virtual_ms;}
typedef struct {uint32_t fd,rest[3];} Service;
static void path(const char *p,char *out) {
    if(p[0]=='/'){snprintf(out,1024,"%s",p);return;}
    const char *root=getenv("SWAGENT_TEST_ROOT");if(!root)root="build/host-sd";
    const char *colon=strchr(p,':');snprintf(out,1024,"%s%s",root,colon?colon+1:p);
}
uint32_t svcSleepThread(int64_t n){if(virtual_clock){virtual_ms+=n/1000000;if(sleep_hook)sleep_hook();}else if(n!=5000000000LL)usleep(n/1000);return 0;}
static _Thread_local const char *receive_fixture;
static _Thread_local size_t receive_offset, receive_length;
static _Thread_local char fixture_request[2048];
const char *host_fixture_request(void){return fixture_request;}
static _Thread_local int receive_error, connect_failure, fixture_connects;
int host_fixture_connects(void){return fixture_connects;}
void host_connect_failure(int error){connect_failure=error;}
void host_receive_bytes(const void *p,size_t n,int error){receive_fixture=p;receive_length=n;receive_offset=0;fixture_connects=0;receive_error=error;}
void host_receive_fixture(const char *p,int error){host_receive_bytes(p,p?strlen(p):0,error);}
static _Thread_local uint64_t receive_step, receive_elapsed;
void host_clock_offset(uint64_t ms);
void host_receive_step(uint64_t ms){receive_step=ms;receive_elapsed=0;}
static _Thread_local const char *reconnect_fixture;
void host_reconnect_fixture(const char *p){reconnect_fixture=p;}
static _Thread_local size_t storm_at;
static _Thread_local int storm_left;
void host_receive_storm(size_t at,int count){storm_at=at;storm_left=count;}
ssize_t sa_recv(int fd,void *p,size_t n,int flags){
    if(!receive_fixture)return recv(fd,p,n,flags);
    if(storm_left && receive_offset>=storm_at){int errors[]={11,115,4,35,116};errno=errors[storm_left%5];storm_left--;if(receive_step){receive_elapsed+=receive_step;host_clock_offset(receive_elapsed);}return -1;}
    size_t left=receive_length-receive_offset;
    if(!left){errno=receive_error;return -1;}
    if(n>left)n=left;
    if(n>1 && receive_step){receive_elapsed+=receive_step;host_clock_offset(receive_elapsed);}
    memcpy(p,receive_fixture+receive_offset,n);receive_offset+=n;return n;
}
ssize_t sa_send(int fd,const void *p,size_t n,int flags){if(receive_fixture){size_t len=n<sizeof(fixture_request)-1?n:sizeof(fixture_request)-1;memcpy(fixture_request,p,len);fixture_request[len]=0;return n;}return send(fd,p,n,flags);}
int sa_errno(void){return errno;}
static atomic_int connect_blocked,connect_entered;
void host_connect_block(int block){atomic_store(&connect_blocked,block);if(block)atomic_store(&connect_entered,0);}
int host_connect_entered(void){return atomic_load(&connect_entered);}
extern int host_test_connect(uint16_t port);
int sa_connect(const char *host,const char *port){
    if(atomic_load(&connect_blocked)){atomic_store(&connect_entered,1);while(atomic_load(&connect_blocked))usleep(1000);errno=ECONNREFUSED;return -1;}
    if(connect_failure){errno=connect_failure;return -1;}
    if(receive_fixture){if(fixture_connects && reconnect_fixture){receive_fixture=reconnect_fixture;receive_length=strlen(receive_fixture);}fixture_connects++;receive_offset=0;return track_socket(open("/dev/null",O_RDONLY));}
    if(!strcmp(host,"127.0.0.1")){int fd=host_test_connect((uint16_t)atoi(port));if(fd<0)errno=ECONNREFUSED;return track_socket(fd);}
    struct addrinfo hints={.ai_family=AF_INET,.ai_socktype=SOCK_STREAM},*ai=NULL;
    if(getaddrinfo(host,port,&hints,&ai))return -1;
    int fd=socket(AF_INET,SOCK_STREAM,0);int rc=connect(fd,ai->ai_addr,ai->ai_addrlen);
    freeaddrinfo(ai);if(rc){close(fd);return -1;}return track_socket(fd);
}
uint32_t sa_open(const char *p,int write,Service *s){char out[1024];path(p,out);int fd=open(out,write?(O_CREAT|O_RDWR|(write==1?O_TRUNC:0)):O_RDONLY,0600);if(fd<0)return errno;s->fd=fd;return 0;}
uint32_t sa_remove(const char *p){char out[1024];path(p,out);return unlink(out)?errno:0;}
void fsFileClose(Service *s){close(s->fd);}
uint32_t fsFileRead(Service *s,int64_t off,uint8_t *p,uint64_t n,uint32_t opt,uint64_t *out){(void)opt;ssize_t r=pread(s->fd,p,n,off);if(r<0)return errno;*out=r;return 0;}
static _Thread_local uint64_t install_write_step, install_write_elapsed;
void host_install_write_step(uint64_t ms){install_write_step=ms;install_write_elapsed=0;}
static void install_written(void){if(install_write_step){install_write_elapsed+=install_write_step;host_clock_offset(install_write_elapsed);}}
uint64_t host_install_write_elapsed(void){return install_write_elapsed;}
uint32_t fsFileWrite(Service *s,int64_t off,const uint8_t *p,uint64_t n,uint32_t opt){(void)opt;if(pwrite(s->fd,p,n,off)!=(ssize_t)n)return errno;install_written();return 0;}
uint32_t fsFileFlush(Service *s){return fsync(s->fd)?errno:0;}
uint32_t fsFileGetSize(Service *s,int64_t *n){struct stat st;if(fstat(s->fd,&st))return errno;*n=st.st_size;return 0;}
void fsFsClose(Service *s){(void)s;}
/* Test fixture CNMT NCA is plain bytes. Real NCA decryption belongs to FSP. */
uint32_t sa_stage_open(const char *name,int64_t size,Service *file,Service *fs){
    (void)name;(void)size;memset(fs,0,sizeof(*fs));
    return sa_open("sdmc:/switch/.host-stage.nca",1,file);
}
uint32_t sa_stage_commit(Service *fs){(void)fs;return 0;}
void sa_stage_close(Service *fs){(void)fs;sa_remove("sdmc:/switch/.host-stage.nca");}
uint32_t sa_cnmt_open(const char *p,Service *file,Service *fs){
    (void)fs;
    if(strncmp(p,"@SystemContent://swagent-install/",33))return 999;
    return sa_open("sdmc:/switch/.host-stage.nca",0,file);
}
static uint32_t fail_write,max_write,registered,deleted,tickets,ns_commands;
void host_reset(uint32_t fail){fail_write=fail;max_write=registered=deleted=tickets=ns_commands=0;}
uint32_t host_stat(uint32_t n){switch(n){case 0:return max_write;case 1:return registered;case 2:return deleted;case 3:return tickets;default:return ns_commands;}}
uint32_t sa_ticket(const void *t,size_t tn,const void *c,size_t cn){(void)c;(void)cn;if(tn<0x350||(((const uint8_t*)t)[0x140+0x146]&0x10))return 999;tickets++;return 0;}
uint32_t ncmInitialize(void){return 0;}void ncmExit(void){}
uint32_t ncmOpenContentStorage(Service *s,uint32_t id){s->fd=id;return 0;}
uint32_t ncmOpenContentMetaDatabase(Service *s,uint32_t id){s->fd=id;return 0;}
void ncmContentStorageClose(Service *s){(void)s;}void ncmContentMetaDatabaseClose(Service *s){(void)s;}
uint32_t ncmContentStorageHas(Service *s,_Bool *out,const void *id){(void)s;(void)id;*out=0;return 0;}
uint32_t ncmContentStorageGeneratePlaceHolderId(Service *s,void *id){(void)s;memset(id,1,16);return 0;}
uint32_t ncmContentStorageCreatePlaceHolder(Service *s,const void *id,const void *ph,int64_t size){(void)s;(void)id;(void)ph;(void)size;return 0;}
uint32_t ncmContentStorageWritePlaceHolder(Service *s,const void *ph,uint64_t off,const void *p,size_t n){(void)s;(void)ph;(void)off;(void)p;if(n>max_write)max_write=n;if(!fail_write)install_written();return fail_write;}
uint32_t ncmContentStorageRegister(Service *s,const void *id,const void *ph){(void)s;(void)id;(void)ph;registered++;return 0;}
uint32_t ncmContentStorageDeletePlaceHolder(Service *s,const void *ph){(void)s;(void)ph;deleted++;return 0;}
uint32_t ncmContentMetaDatabaseSet(Service *s,const void *key,const void *p,uint64_t n){(void)s;(void)key;if(n<8||((const uint8_t*)p)[2]!=2)return 999;return 0;}
uint32_t ncmContentMetaDatabaseCommit(Service *s){(void)s;return 0;}
uint32_t nsInitialize(void){return 0;}void nsExit(void){}
uint32_t nsCountApplicationContentMeta(uint64_t app,int32_t *out){(void)app;*out=0;return 0x410;}
uint32_t sa_ns(uint32_t cmd,const void *in,uint32_t n,void *p,size_t size,uint32_t *count){(void)in;(void)n;(void)p;(void)size;(void)count;ns_commands|=1u<<(cmd==16?0:cmd==17?1:2);return 0;}

uint32_t sa_rename(const char *a,const char *b){char from[1024],to[1024];path(a,from);path(b,to);return rename(from,to)?errno:0;}
static uint32_t launch_result, launch_calls;
static atomic_int pad_opened;
static uint64_t launched_title;
uint64_t host_launched_title(void){return launched_title;}
uint32_t host_launch_calls(void){return launch_calls;}
void host_launch_result(uint32_t rc){launch_result=rc;launch_calls=0;launched_title=0;}
uint32_t sa_request_launch(uint64_t title){launched_title=title;launch_calls++;return launch_result;}
uint32_t sa_launch(uint64_t *pid){assert(!atomic_load(&pad_opened));*pid=123;return launch_result;}
static uint32_t process_failure, terminated, info_exits;
void host_process_reset(uint32_t fail){process_failure=fail;terminated=info_exits=0;}
uint32_t host_process_stat(uint32_t n){return n?info_exits:terminated;}
uint32_t svcGetProcessId(uint64_t *pid,uint32_t handle){if(handle!=0xffff8001)return 999;*pid=456;return process_failure==1?77:0;}
uint32_t sa_terminate(uint64_t pid){terminated=(uint32_t)pid;return process_failure==2?88:0;}
uint32_t svcGetProcessList(int32_t *count,uint64_t *pids,uint32_t capacity){
    if(process_failure==3)return 99;
    *count=process_failure==6?1025:2;
    if(capacity>=2){pids[0]=123;pids[1]=456;}
    return 0;
}
uint32_t pminfoInitialize(void){return process_failure==4?100:0;}
void pminfoExit(void){info_exits++;}
uint32_t pminfoGetProgramId(uint64_t *program_id,uint64_t pid){
    if(process_failure==5 || (process_failure==7 && pid==123))return 527;
    *program_id=pid==456?0x430000000000000bULL:0x0100123400000000ULL;return 0;
}

uint32_t sa_sd_space(int64_t *total,int64_t *free_space){
    if(process_failure==8)return 102;
    *total=64000000000LL;*free_space=512500000LL;return 0;
}

static uint32_t reinit_failures;
void host_reinit_failures(uint32_t n){reinit_failures=n;}
uint32_t sa_net_reinit(void){if(reinit_failures){reinit_failures--;return 123;}return 0;}

typedef struct { uint32_t flags; int32_t handheld, console; } SleepSettings;
static SleepSettings host_sleep = {0xa5, 2, 3};
static uint32_t settings_fail;
void host_settings_fail(uint32_t fail) { settings_fail = fail; }
uint32_t setsysInitialize(void) { return settings_fail == 1 ? 91 : 0; }
void setsysExit(void) {}
uint32_t setsysGetSleepSettings(SleepSettings *out) { *out = host_sleep; return settings_fail == 2 ? 92 : 0; }
uint32_t setsysSetSleepSettings(const SleepSettings *in) {
    if (settings_fail == 3) return 93;
    if (in->flags != 0xa5) return 94;
    host_sleep = *in;
    if (settings_fail == 4) host_sleep.console = 5;
    return 0;
}
uint32_t sa_setting_read(uint32_t key, char *out, size_t capacity) {
    const char *values[] = {"23.0.0", "Switch\r\nname", "XAW000000", "87%", "42 C"};
    snprintf(out, capacity, "%s", values[key]); return 0;
}

static uint32_t power_fail, power_charger;
void host_power_fixture(uint32_t fail, uint32_t charger) { power_fail=fail; power_charger=charger; }
uint32_t sa_power_psm(uint32_t *percent, uint32_t *charger) {
    *percent=87; *charger=power_charger; return power_fail==2?92:0;
}
uint32_t sa_power_gauge(uint8_t *voltage, uint8_t *current) {
    voltage[0]=0x00; voltage[1]=0xb9; /* 3700mV */
    current[0]=0x00; current[1]=0xe7; /* -1000mA */
    return power_fail==1?91:0;
}

unsigned sa_mkdir(const char *p) { (void)p; return 1; }
unsigned sa_dir_open(const char *p, void *d) { (void)p; (void)d; return 1; }
unsigned sa_dir_read(void *d, char *n, void *s, void *t, void *c) { (void)d; (void)n; (void)s; (void)t; (void)c; return 1; }
void fsDirClose(void *d) { (void)d; }
uint32_t sa_wifi(uint32_t join, const uint8_t *profile, uint8_t *records, int32_t *count) {
    (void)join; (void)profile; (void)records; *count=0; return 123;
}

void sa_timeout(int fd,int seconds) {
    struct timeval t={seconds,0};
    setsockopt(fd,SOL_SOCKET,SO_RCVTIMEO,&t,sizeof(t));
    setsockopt(fd,SOL_SOCKET,SO_SNDTIMEO,&t,sizeof(t));
}

#include <time.h>
static atomic_uint_fast64_t clock_offset;
void host_clock_offset(uint64_t ms){atomic_store(&clock_offset,ms);}
uint64_t sa_now_ms(void) { if(virtual_clock)return virtual_ms; struct timespec t; clock_gettime(CLOCK_MONOTONIC,&t); return (uint64_t)t.tv_sec*1000+t.tv_nsec/1000000+atomic_load(&clock_offset); }
static _Thread_local int mock_listen_errno;
void host_listen_failure(int error){mock_listen_errno=error;}
static _Thread_local int mock_listener, mock_accept=-1, mock_accept_errno;
void host_listener_fixture(int enabled,int client,int error) { mock_listener=enabled; mock_accept=client; mock_accept_errno=error; }
void sa_listener_context(uint64_t old,uint64_t next,uint64_t requested) {(void)old;(void)next;(void)requested;}
static atomic_int listener_closes;
static _Thread_local int listener_opens;
static _Thread_local void (*listen_hook)(void);
void host_listen_hook(void (*hook)(void)){listen_hook=hook;}
int host_listener_count(int closes){return closes?atomic_load(&listener_closes):listener_opens;}
static _Thread_local uint64_t last_listen_ms;
uint64_t host_last_listen_ms(void){return last_listen_ms;}
int sa_listen(void) { last_listen_ms=sa_now_ms();if(virtual_clock && listen_times_count<1024)listen_times[listen_times_count++]=last_listen_ms;listener_opens++;if(listen_hook){void (*hook)(void)=listen_hook;listen_hook=NULL;hook();} if(mock_listen_errno)return -mock_listen_errno; if(mock_listener)return listener_fd=socket(AF_INET,SOCK_STREAM,0); int fd=socket(AF_INET,SOCK_STREAM,0),one=1; setsockopt(fd,SOL_SOCKET,SO_REUSEADDR,&one,sizeof(one)); struct sockaddr_in a={.sin_family=AF_INET,.sin_port=htons(6000),.sin_addr={htonl(INADDR_LOOPBACK)}}; if(bind(fd,(void*)&a,sizeof(a))||listen(fd,4)){int e=errno;close(fd);return -e;} fcntl(fd,F_SETFL,O_NONBLOCK);return listener_fd=fd; }
int sa_accept(int fd) { if(mock_listener) { if(mock_accept<0) { errno=mock_accept_errno;return -1; } int client=mock_accept;mock_accept=-1;fcntl(client,F_SETFL,O_NONBLOCK);return track_socket(client); } return track_socket(accept(fd,NULL,NULL)); }

#include <pthread.h>
uint64_t sa_thread_id(void) { return (uint64_t)(uintptr_t)pthread_self(); }

int sa_nonblocking(int fd) { int flags=fcntl(fd,F_GETFL); return flags>=0 && (flags&O_NONBLOCK); }

const char *sa_version(void) { return "swagent-1.37-rs"; }
static _Thread_local int host_nro, host_quit;
void host_edition(int nro) { host_nro=nro; host_quit=0; }
int host_did_quit(void) { return host_quit; }
int sa_is_nro(void) { return host_nro; }
void sa_quit(void) { host_quit=1; }

static uint64_t pad_thread;
static atomic_int pad_count;
static atomic_uint_fast64_t pad_events[32];
static atomic_uint pad_open_fail, pad_set_fail;
static atomic_uint_fast64_t pad_fail_mask;

void host_pad_reset(void) {
    assert(!atomic_load(&pad_opened));
    atomic_store(&pad_count,0);
    atomic_store(&pad_open_fail,0);
    atomic_store(&pad_set_fail,0);
}
void host_pad_fail(uint32_t open, uint32_t set, uint64_t mask) {
    atomic_store(&pad_open_fail,open);
    atomic_store(&pad_fail_mask,mask);
    atomic_store(&pad_set_fail,set);
}
int host_pad_count(void) { return atomic_load(&pad_count); }
int host_pad_connected(void) { return atomic_load(&pad_opened); }
uint64_t host_pad_event(int index) { return atomic_load(&pad_events[index]); }
uint32_t sa_pad_open(void) {
    assert(!atomic_load(&pad_opened));
    uint32_t rc=atomic_exchange(&pad_open_fail,0);
    if (rc) return rc;
    pad_thread=sa_thread_id();
    atomic_store(&pad_opened,1);
    return 0;
}
uint32_t sa_pad_set(uint64_t mask) {
    assert(atomic_load(&pad_opened) && sa_thread_id()==pad_thread);
    int index=atomic_load(&pad_count);
    assert(index<32);
    atomic_store(&pad_events[index],mask);
    atomic_store(&pad_count,index+1);
    if (mask==atomic_load(&pad_fail_mask)) return atomic_exchange(&pad_set_fail,0);
    return 0;
}
uint32_t sa_pad_close(void) {
    uint32_t rc=sa_pad_set(0);
    atomic_store(&pad_opened,0);
    return rc;
}

void sa_persist(const char *p,size_t n){(void)p;(void)n;}
size_t sa_log_tail(uint8_t *p,size_t n){const char *s="previous boot evidence\n";size_t len=strlen(s);if(n<len)return 0;memcpy(p,s,len);return len;}
uint32_t sa_installed(int32_t offset,uint64_t *title,uint8_t *name,size_t capacity,int32_t *count){(void)capacity;*count=offset==0;if(*count){*title=0x430000000000000bULL;memcpy(name,"stale swagent",14);}return 0;}
uint32_t sa_installed_delete(uint64_t title){(void)title;return 0;}

static pthread_mutex_t jobs_mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t jobs_cond = PTHREAD_COND_INITIALIZER;
static unsigned jobs_count;
void sa_jobs_init(void) { pthread_mutex_lock(&jobs_mutex); jobs_count=0; pthread_mutex_unlock(&jobs_mutex); }
void sa_jobs_signal(void) { pthread_mutex_lock(&jobs_mutex); jobs_count++; pthread_cond_signal(&jobs_cond); pthread_mutex_unlock(&jobs_mutex); }
void sa_jobs_wait(void) { pthread_mutex_lock(&jobs_mutex); while(!jobs_count) pthread_cond_wait(&jobs_cond,&jobs_mutex); jobs_count--; pthread_mutex_unlock(&jobs_mutex); }

static atomic_int heartbeat_stop,heartbeat_fd,heartbeat_error;
static _Thread_local int heartbeat_test_run;
void host_heartbeat_run(void){heartbeat_test_run=1;}
int sa_stopping(void) { return heartbeat_test_run==2 || atomic_load(&heartbeat_stop); }
void sa_listener_close(int fd) { if(listener_fd==fd){listener_fd=-1;atomic_fetch_add(&listener_closes,1);close(fd);} }

uint32_t sa_dump_meta(uint64_t title,uint32_t *storage,void *infos,uint32_t capacity,uint32_t *count) {
    (void)title;(void)storage;(void)infos;(void)capacity;(void)count;return 2;
}
uint32_t sa_dump_read(uint32_t storage,const void *id,uint64_t offset,void *bytes,size_t size) {
    (void)storage;(void)id;(void)offset;(void)bytes;(void)size;return 2;
}
uint32_t sa_dump_ticket(uint32_t storage,const void *infos,uint32_t count,void *rights,void *ticket,size_t tcap,size_t *tn,void *cert,size_t ccap,size_t *cn) {
    (void)storage;(void)infos;(void)count;(void)rights;(void)ticket;(void)tcap;(void)tn;(void)cert;(void)ccap;(void)cn;return 2;
}

uint32_t sa_dump_mkdir(const char *p) { char out[1024]; path(p,out); return mkdir(out,0700)==0 || errno==EEXIST ? 0 : errno; }

static _Thread_local int health_failure;
void host_listener_health_failure(int bad) { health_failure=bad; }
int sa_listener_health(int fd,int stale) {
    if(health_failure || stale) { return -EBADF; }
    (void)fd;
    return 0;
}

static _Thread_local int log_disabled;
void host_log_disabled(int disabled){log_disabled=disabled;}
int sa_log_alive(void){return !log_disabled;}

int host_heartbeat_error(void){return atomic_load(&heartbeat_error);}
void host_heartbeat_stop(int stop){atomic_store(&heartbeat_stop,stop);if(!stop)atomic_store(&heartbeat_error,0);}
int host_heartbeat_fd(void){return atomic_load(&heartbeat_fd);}
static atomic_int heartbeat_nonblocking_errno, heartbeat_health_failure;
void host_heartbeat_nonblocking_failure(int error){atomic_store(&heartbeat_nonblocking_errno,error);}
void host_heartbeat_health_failure(int bad){atomic_store(&heartbeat_health_failure,bad);}
static int heartbeat_nonblocking(int fd){
    int e=atomic_load(&heartbeat_nonblocking_errno);
    if(e){errno=e;return -1;}
    return fcntl(fd,F_SETFL,O_NONBLOCK);
}
int sa_heartbeat_listen(void){
    int fd=socket(AF_INET,SOCK_STREAM,0); if(fd<0)return -errno;
    int one=1; setsockopt(fd,SOL_SOCKET,SO_REUSEADDR,&one,sizeof(one));
    struct sockaddr_in a={.sin_family=AF_INET,.sin_port=htons(6001),.sin_addr={htonl(INADDR_LOOPBACK)}};
    if((!heartbeat_test_run && (bind(fd,(void*)&a,sizeof(a))<0 || listen(fd,8)<0)) || heartbeat_nonblocking(fd)<0){
        int e=errno;atomic_store(&heartbeat_error,e);close(fd);return -e;
    }
    atomic_store(&heartbeat_fd,fd);return fd;
}
int sa_heartbeat_accept(int fd){
    if(heartbeat_test_run && mock_accept<0){heartbeat_test_run=2;errno=EAGAIN;return -1;}
    int c;if(heartbeat_test_run){c=mock_accept;mock_accept=-1;}else c=accept(fd,NULL,NULL);
    if(c>=0 && heartbeat_nonblocking(c)<0){int e=errno;close(c);errno=e;return -1;}
    return c;
}
int sa_heartbeat_health(int fd){
    int accepting=0,error=0; socklen_t n=sizeof(int);
    if(atomic_load(&heartbeat_health_failure))return 0;
    if(getsockopt(fd,SOL_SOCKET,SO_ACCEPTCONN,&accepting,&n)<0 || !accepting)return 0;
    n=sizeof(int);return getsockopt(fd,SOL_SOCKET,SO_ERROR,&error,&n)==0 && !error;
}

static atomic_int reboot_calls, reboot_logged, reboot_log_rc;
static int mem_reboot_saw_handle;
static int mem_handle_open; /* defined with the mem mock at the end of this file */
void host_reboot_reset(void){atomic_store(&reboot_calls,0);atomic_store(&reboot_logged,0);atomic_store(&reboot_log_rc,0);}
void host_reboot_log_failure(int rc){atomic_store(&reboot_log_rc,rc);}
int host_reboot_stat(int n){return atomic_load(n ? &reboot_logged : &reboot_calls);}
uint32_t sa_reboot_log(void){atomic_store(&reboot_logged,1);return atomic_load(&reboot_log_rc);}
uint32_t sa_reboot(void){assert(!atomic_load(&pad_opened));mem_reboot_saw_handle=mem_handle_open;atomic_fetch_add(&reboot_calls,1);return 91;}

static _Thread_local uint32_t shot_rc, shot_stage;
static _Thread_local uint64_t shot_size;
void host_shot_fixture(uint32_t rc, uint32_t stage, uint64_t size) {
    shot_rc=rc; shot_stage=stage; shot_size=size;
}
uint32_t sa_capture_jpeg(void *buf, size_t capacity, uint64_t *size, uint32_t *stage) {
    *stage=shot_stage; *size=shot_size;
    if (!shot_rc && shot_size>=4 && shot_size<=capacity) {
        memset(buf,0x42,shot_size);
        unsigned char *p=buf;
        p[0]=0xff;p[1]=0xd8;p[shot_size-2]=0xff;p[shot_size-1]=0xd9;
    }
    return shot_rc;
}

/* ===== Real drain/continue state machine: kernel ABI doubles =====
 * native/shim.c is included below with SA_MEM_HOST so the production
 * debug-event core (drain, svcContinueDebugEvent(0x5), busy retry, exit
 * classification, event-pump thread) compiles verbatim into this test
 * binary. The doubles simulate the Horizon kernel: a fake KDebug handle
 * with an event queue, a stopped flag only svcContinueDebugEvent(0x5)
 * clears, ResultBusy when events remain queued, and pthread doubles for
 * the pump thread and its wait/cancel handshake. */
typedef uint8_t  u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int32_t  s32;
typedef uint32_t Handle;
typedef uint32_t Result;
#define INVALID_HANDLE 0u
#define R_SUCCEEDED(res) ((res)==0)
#define R_FAILED(res) ((res)!=0)
#define MAKERESULT(module,description) ((uint32_t)((((module)&0x1FF)) | (((description)&0x1FFF)<<9)))
enum { Module_Kernel=1, Module_Libnx=345 };
enum {
    KernelError_OutOfDebugEvents=70,
    KernelError_InvalidAddress=102,
    KernelError_InvalidHandle=114,
    KernelError_Cancelled=118,
    KernelError_AlreadyExists=122,
};
enum { LibnxError_NotFound=9 };
#define KERNELRESULT(description) MAKERESULT(Module_Kernel, KernelError_##description)
#define InfoType_AliasRegionAddress   2u
#define InfoType_AliasRegionSize      3u
#define InfoType_HeapRegionAddress    4u
#define InfoType_HeapRegionSize       5u
#define InfoType_AslrRegionAddress   12u
#define InfoType_AslrRegionSize      13u
typedef struct {
    uint32_t type;
    uint32_t flags;
    uint64_t thread_id;
    union {
        struct { uint64_t program_id, process_id; char name[12]; uint32_t flags; void *user_exception_context_address; } create_process;
        struct { uint32_t reason; } exit_process;
        struct { uint32_t reason; } exit_thread;
        struct { uint32_t type; void *address; union { uint64_t raw[4]; } specific; } exception;
    } info;
} DebugEventInfo;
typedef struct { uint64_t addr, size; uint32_t type, attr, perm, ipc_refcount, device_refcount, padding; } MemoryInfo;
typedef struct { uint8_t build_id[0x20]; uint64_t base_address, size; } LoaderModuleInfo;
/* libnx Mutex is zero-initialized on device; pthread mutexes are not, so the
 * host double lazily initializes zeroed storage under a bootstrap lock. */
typedef struct { uint32_t magic; pthread_mutex_t m; } Mutex;
static pthread_mutex_t host_mutex_boot = PTHREAD_MUTEX_INITIALIZER;
static void host_mutex_init(Mutex *m) {
    if (m->magic) return;
    pthread_mutex_lock(&host_mutex_boot);
    if (!m->magic) { pthread_mutex_init(&m->m,NULL); m->magic=0x4D555458u; }
    pthread_mutex_unlock(&host_mutex_boot);
}
static void mutexLock(Mutex *m) { host_mutex_init(m); pthread_mutex_lock(&m->m); }
static void mutexUnlock(Mutex *m) { pthread_mutex_unlock(&m->m); }
/* mem_try_busy simulates watchdog lock contention for mutexTryLock. */
static int mem_try_busy;
static int mutexTryLock(Mutex *m) { host_mutex_init(m); return !mem_try_busy && pthread_mutex_trylock(&m->m)==0; }
typedef struct Thread {
    uint32_t handle;
    pthread_t tid;
    int running;
    void (*entry)(void *);
    void *arg;
} Thread;
static Thread *host_thread_registry;
#define HOST_DBG_HANDLE 0x10u
#define HOST_THREAD_HANDLE 0x20u

/* Fixture state: one mutex guards every double and counter; fx_wake is the
 * fake kernel "debug handle signaled" broadcast (queue non-empty or dead). */
static pthread_mutex_t fx = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t fx_wake = PTHREAD_COND_INITIALIZER;
static int fx_cancel, fx_stopped, mem_fx_terminated;
static uint32_t threadWaitForExit(Thread *t);
typedef struct { uint32_t type, flags, exc; } HostDbgEvent;
static HostDbgEvent mem_evq[2048];
static int mem_evq_head, mem_evq_count;
typedef struct { uint64_t addr, size; uint32_t type, attr, perm, pad; } HostRegion;
static uint64_t mem_pid, mem_title;
static uint64_t mem_main_base, mem_main_size, mem_heap_base, mem_heap_size;
static uint64_t mem_alias_base, mem_alias_size, mem_aslr_base, mem_aslr_size;
static uint32_t mem_app_rc, mem_app_stage, mem_attach_rc, mem_attach_stage;
static uint32_t mem_read_fault_rc, mem_read_fault_after, mem_read_ok;
static uint32_t mem_query_fault_rc, mem_query_fault_after, mem_query_ok;
static uint32_t mem_threads, mem_attach_exit, mem_busy_race;
static HostRegion mem_regions[512];
static int mem_region_count, mem_exit_pending;
static uint32_t mem_attach_calls, mem_detach_calls, mem_read_calls;
static uint32_t mem_continue_calls, mem_last_flags, mem_events_drained;
static uint32_t mem_thread_starts, mem_pump_exits;
/* mem_handle_open and mem_reboot_saw_handle are declared next to sa_reboot. */
static void host_evq_push(uint32_t type, uint32_t flags, uint32_t exc) {
    if (mem_evq_count>=2048) return;
    mem_evq[(mem_evq_head+mem_evq_count)%2048].type=type;
    mem_evq[(mem_evq_head+mem_evq_count)%2048].flags=flags;
    mem_evq[(mem_evq_head+mem_evq_count)%2048].exc=exc;
    mem_evq_count++;
    if (type!=2) fx_stopped=1; /* a stopped event suspends the target */
    pthread_cond_broadcast(&fx_wake);
}

/* pm:dmnt / ldr:dmnt command-scoped service doubles. */
static uint32_t pmdmntInitialize(void) { return mem_app_rc && mem_app_stage==1 ? mem_app_rc : 0; }
static void pmdmntExit(void) {}
static uint32_t pmdmntGetApplicationProcessId(uint64_t *pid) {
    if (mem_app_rc && mem_app_stage==2) return mem_app_rc;
    *pid=mem_pid;
    return 0;
}
static uint32_t pmdmntGetProgramId(uint64_t *program_id, uint64_t pid) { (void)pid; *program_id=mem_title; return 0; }
static uint32_t ldrDmntInitialize(void) { return mem_attach_rc && mem_attach_stage==3 ? mem_attach_rc : 0; }
static void ldrDmntExit(void) {}
static uint32_t ldrDmntGetProcessModuleInfo(uint64_t pid, LoaderModuleInfo *out, size_t max_out, int32_t *num) {
    (void)pid;
    if (max_out<1) return KERNELRESULT(InvalidHandle);
    if (mem_attach_rc && mem_attach_stage==4) return mem_attach_rc;
    memset(out,0,max_out*sizeof(*out));
    *num=0;
    if (max_out>=2) {
        out[0].base_address=0x700000; out[0].size=0x100000; /* rtld */
        out[1].base_address=mem_main_base; out[1].size=mem_main_size; /* main */
        *num=2;
    }
    return 0;
}

/* Kernel debug SVC doubles. */
static uint32_t svcDebugActiveProcess(uint32_t *out, uint64_t pid) {
    (void)pid;
    if (mem_attach_rc && mem_attach_stage==1) return mem_attach_rc;
    pthread_mutex_lock(&fx);
    *out=HOST_DBG_HANDLE;
    mem_handle_open=1;
    mem_attach_calls++;
    fx_stopped=1; /* KDebugBase::Attach suspends every target thread */
    mem_evq_head=mem_evq_count=0;
    /* Attach burst: CreateProcess + CreateThread x N + Exception(DebuggerAttached). */
    host_evq_push(0,1,0);
    for (uint32_t i=0;i<mem_threads;i++) host_evq_push(1,1,0);
    host_evq_push(4,1,4);
    if (mem_attach_exit) host_evq_push(2,0,0);
    pthread_mutex_unlock(&fx);
    return 0;
}
static uint32_t svcGetDebugEvent(DebugEventInfo *out, uint32_t debug) {
    (void)debug;
    pthread_mutex_lock(&fx);
    if (mem_attach_rc && mem_attach_stage==2) { pthread_mutex_unlock(&fx); return mem_attach_rc; }
    if (mem_fx_terminated) { pthread_mutex_unlock(&fx); return 0x41001u; }
    if (!mem_handle_open) { pthread_mutex_unlock(&fx); return KERNELRESULT(InvalidHandle); }
    if (!mem_evq_count) { pthread_mutex_unlock(&fx); return KERNELRESULT(OutOfDebugEvents); }
    HostDbgEvent e=mem_evq[mem_evq_head];
    mem_evq_head=(mem_evq_head+1)%2048;
    mem_evq_count--;
    mem_events_drained++;
    memset(out,0,sizeof(*out));
    out->type=e.type;
    out->flags=e.flags;
    out->thread_id=0x1000+mem_events_drained;
    if (e.type==4) out->info.exception.type=e.exc;
    pthread_mutex_unlock(&fx);
    return 0;
}
static uint32_t svcContinueDebugEvent(uint32_t debug, uint32_t flags, uint64_t *tid_list, uint32_t num_tids) {
    (void)debug; (void)tid_list; (void)num_tids;
    pthread_mutex_lock(&fx);
    mem_last_flags=flags;
    if (!mem_handle_open) { pthread_mutex_unlock(&fx); return KERNELRESULT(InvalidHandle); }
    if (mem_fx_terminated) { pthread_mutex_unlock(&fx); return 0x41001u; }
    if (mem_busy_race) {
        /* A new event raced in after the final OutOfDebugEvents. */
        mem_busy_race--;
        host_evq_push(1,1,0);
        pthread_mutex_unlock(&fx);
        return 0xF401u;
    }
    if (mem_evq_count) { pthread_mutex_unlock(&fx); return 0xF401u; }
    if (flags!=0x5u) { pthread_mutex_unlock(&fx); return 0xF001u; }
    fx_stopped=0;
    mem_continue_calls++;
    pthread_mutex_unlock(&fx);
    return 0;
}
static uint32_t svcCloseHandle(uint32_t handle) {
    if (handle!=HOST_DBG_HANDLE) return 0;
    pthread_mutex_lock(&fx);
    if (mem_handle_open) { mem_handle_open=0; mem_detach_calls++; }
    pthread_mutex_unlock(&fx);
    return 0;
}
static uint32_t svcWaitSynchronization(int32_t *index, const uint32_t *handles, int32_t count, uint64_t timeout) {
    (void)timeout;
    /* Waiting on the pump's thread handle joins it, as on device. */
    if (count==1 && handles[0]==HOST_THREAD_HANDLE && host_thread_registry)
        return threadWaitForExit(host_thread_registry);
    if (count!=1 || handles[0]!=HOST_DBG_HANDLE) return KERNELRESULT(InvalidHandle);
    pthread_mutex_lock(&fx);
    for (;;) {
        if (fx_cancel) { fx_cancel=0; pthread_mutex_unlock(&fx); return KERNELRESULT(Cancelled); }
        if (mem_evq_count || mem_fx_terminated) { *index=0; pthread_mutex_unlock(&fx); return 0; }
        pthread_cond_wait(&fx_wake,&fx);
    }
}
static uint32_t svcCancelSynchronization(uint32_t thread) {
    if (thread!=HOST_THREAD_HANDLE) return KERNELRESULT(InvalidHandle);
    pthread_mutex_lock(&fx);
    fx_cancel=1;
    pthread_cond_broadcast(&fx_wake);
    pthread_mutex_unlock(&fx);
    return 0;
}
static uint32_t svcGetInfo(uint64_t *out, uint32_t info_type, uint32_t handle, uint64_t sub) {
    (void)handle; (void)sub;
    if (info_type==InfoType_HeapRegionAddress && mem_attach_rc && mem_attach_stage==5) return mem_attach_rc;
    pthread_mutex_lock(&fx);
    uint32_t rc=0;
    switch (info_type) {
        case InfoType_AliasRegionAddress: *out=mem_alias_base; break;
        case InfoType_AliasRegionSize: *out=mem_alias_size; break;
        case InfoType_HeapRegionAddress: *out=mem_heap_base; break;
        case InfoType_HeapRegionSize: *out=mem_heap_size; break;
        case InfoType_AslrRegionAddress: *out=mem_aslr_base; break;
        case InfoType_AslrRegionSize: *out=mem_aslr_size; break;
        default: rc=999;
    }
    pthread_mutex_unlock(&fx);
    return rc;
}
static uint32_t svcQueryDebugProcessMemory(MemoryInfo *out, uint32_t *pageinfo, uint32_t debug, uint64_t addr) {
    (void)debug;
    *pageinfo=0;
    memset(out,0,sizeof(*out));
    pthread_mutex_lock(&fx);
    uint32_t rc;
    if (!mem_handle_open) rc=KERNELRESULT(InvalidHandle);
    else if (mem_query_fault_rc && mem_query_ok>=mem_query_fault_after) {
        rc=mem_query_fault_rc;
        if (rc==0x41001u) mem_fx_terminated=1;
    } else {
        mem_query_ok++;
        rc=0xCC01u;
        for (int i=0;i<mem_region_count;i++) {
            uint64_t end=mem_regions[i].addr+mem_regions[i].size;
            if (addr<end) {
                if (mem_regions[i].addr>addr) { out->addr=addr; out->size=mem_regions[i].addr-addr; }
                else { out->addr=mem_regions[i].addr; out->size=mem_regions[i].size; out->type=mem_regions[i].type; out->attr=mem_regions[i].attr; out->perm=mem_regions[i].perm; }
                rc=0;
                break;
            }
        }
    }
    pthread_mutex_unlock(&fx);
    return rc;
}
static uint32_t svcReadDebugProcessMemory(void *buf, uint32_t debug, uint64_t addr, size_t size) {
    (void)debug;
    pthread_mutex_lock(&fx);
    mem_read_calls++;
    uint32_t rc;
    if (!mem_handle_open) rc=KERNELRESULT(InvalidHandle);
    else if (mem_read_fault_rc && mem_read_ok>=mem_read_fault_after) {
        rc=mem_read_fault_rc;
        if (rc==0x41001u) mem_fx_terminated=1;
    } else {
        mem_read_ok++;
        uint8_t *p=buf;
        for (size_t i=0;i<size;i++) p[i]=(uint8_t)((addr+(uint64_t)i)&0xff);
        rc=0;
    }
    pthread_mutex_unlock(&fx);
    return rc;
}

/* Thread primitives: the pump runs as a real pthread so the wait/wake and
 * cancel/join teardown paths execute on host exactly as on device. */
static void *host_thread_trampoline(void *p) {
    Thread *t=p;
    t->entry(t->arg);
    pthread_mutex_lock(&fx);
    mem_pump_exits++;
    pthread_mutex_unlock(&fx);
    return NULL;
}
static uint32_t threadCreate(Thread *t, void (*entry)(void *), void *arg, void *stack, size_t stack_sz, int prio, int cpuid) {
    (void)stack; (void)stack_sz; (void)prio; (void)cpuid;
    t->handle=HOST_THREAD_HANDLE;
    t->tid=(pthread_t)0;
    t->running=0;
    t->entry=entry;
    t->arg=arg;
    host_thread_registry=t;
    return 0;
}
static uint32_t threadStart(Thread *t) {
    if (pthread_create(&t->tid,NULL,host_thread_trampoline,t)) return 1;
    pthread_mutex_lock(&fx);
    mem_thread_starts++;
    t->running=1;
    pthread_mutex_unlock(&fx);
    return 0;
}
static uint32_t threadWaitForExit(Thread *t) {
    if (t->running) { pthread_join(t->tid,NULL); t->running=0; }
    return 0;
}
static uint32_t threadClose(Thread *t) { return threadWaitForExit(t); }

/* The production core: sa_mem_app_pid, sa_mem_attach, sa_mem_detach,
 * sa_mem_poll, sa_mem_query, sa_mem_read, the drain/continue state machine
 * and the event pump, compiled verbatim from native/shim.c. */
#define SA_MEM_HOST 1
#include "../native/shim.c"

void host_mem_reset(void) {
    /* Join any pump and close any handle left over by a previous test. */
    sa_mem_detach();
    sa_mem_host_reset();
    pthread_mutex_lock(&fx);
    mem_pid=mem_title=0;
    mem_main_base=mem_main_size=mem_heap_base=mem_heap_size=0;
    mem_alias_base=mem_alias_size=mem_aslr_base=mem_aslr_size=0;
    mem_app_rc=mem_app_stage=mem_attach_rc=mem_attach_stage=0;
    mem_read_fault_rc=mem_read_fault_after=mem_read_ok=0;
    mem_query_fault_rc=mem_query_fault_after=mem_query_ok=0;
    mem_threads=4;
    mem_attach_exit=mem_busy_race=0;
    mem_region_count=0;
    mem_handle_open=0;
    mem_exit_pending=0;
    mem_try_busy=0;
    fx_cancel=fx_stopped=mem_fx_terminated=0;
    mem_evq_head=mem_evq_count=0;
    mem_attach_calls=mem_detach_calls=mem_read_calls=0;
    mem_continue_calls=mem_last_flags=mem_events_drained=0;
    mem_thread_starts=mem_pump_exits=0;
    mem_reboot_saw_handle=0;
    pthread_mutex_unlock(&fx);
}
void host_mem_set_app(uint64_t pid, uint64_t title_id, uint32_t rc, uint32_t stage) {
    pthread_mutex_lock(&fx);
    mem_pid=pid; mem_title=title_id; mem_app_rc=rc; mem_app_stage=stage;
    pthread_mutex_unlock(&fx);
}
void host_mem_set_attach_fault(uint32_t rc, uint32_t stage) {
    pthread_mutex_lock(&fx);
    mem_attach_rc=rc; mem_attach_stage=stage;
    pthread_mutex_unlock(&fx);
}
void host_mem_set_attach_exit(int exit) { pthread_mutex_lock(&fx); mem_attach_exit=exit; pthread_mutex_unlock(&fx); }
void host_mem_set_threads(uint32_t threads) { pthread_mutex_lock(&fx); mem_threads=threads; pthread_mutex_unlock(&fx); }
void host_mem_set_busy_race(uint32_t races) { pthread_mutex_lock(&fx); mem_busy_race=races; pthread_mutex_unlock(&fx); }
void host_mem_set_bases(uint64_t main_b, uint64_t main_s, uint64_t heap_b, uint64_t heap_s,
                        uint64_t alias_b, uint64_t alias_s, uint64_t aslr_b, uint64_t aslr_s) {
    pthread_mutex_lock(&fx);
    mem_main_base=main_b; mem_main_size=main_s; mem_heap_base=heap_b; mem_heap_size=heap_s;
    mem_alias_base=alias_b; mem_alias_size=alias_s; mem_aslr_base=aslr_b; mem_aslr_size=aslr_s;
    pthread_mutex_unlock(&fx);
}
void host_mem_add_region(uint64_t addr, uint64_t size, uint32_t type, uint32_t perm) {
    pthread_mutex_lock(&fx);
    if (mem_region_count>=512) { pthread_mutex_unlock(&fx); return; }
    int i=mem_region_count;
    while (i>0 && mem_regions[i-1].addr>addr) { mem_regions[i]=mem_regions[i-1]; i--; }
    mem_regions[i].addr=addr; mem_regions[i].size=size;
    mem_regions[i].type=type; mem_regions[i].attr=0; mem_regions[i].perm=perm; mem_regions[i].pad=0;
    mem_region_count++;
    pthread_mutex_unlock(&fx);
}
void host_mem_set_read_fault(uint32_t rc, uint32_t after_calls) {
    pthread_mutex_lock(&fx);
    mem_read_fault_rc=rc; mem_read_fault_after=after_calls;
    pthread_mutex_unlock(&fx);
}
void host_mem_set_query_fault(uint32_t rc, uint32_t after_calls) {
    pthread_mutex_lock(&fx);
    mem_query_fault_rc=rc; mem_query_fault_after=after_calls;
    pthread_mutex_unlock(&fx);
}
void host_mem_trigger_exit(int pending) {
    if (!pending) return;
    pthread_mutex_lock(&fx);
    if (mem_handle_open) host_evq_push(2,0,0); /* ExitProcess, flags=0 */
    pthread_mutex_unlock(&fx);
}
void host_mem_set_try_busy(int busy) { mem_try_busy=busy; }
void host_mem_queue_event(uint32_t type, uint32_t flags, uint32_t exc) {
    pthread_mutex_lock(&fx);
    host_evq_push(type,flags,exc);
    pthread_mutex_unlock(&fx);
}
uint32_t host_mem_stat(uint32_t which) {
    pthread_mutex_lock(&fx);
    uint32_t v;
    switch (which) {
        case 0: v=mem_attach_calls; break;
        case 1: v=mem_detach_calls; break;
        case 2: v=mem_read_calls; break;
        case 3: v=(uint32_t)mem_handle_open; break;
        case 4: v=(uint32_t)mem_reboot_saw_handle; break;
        case 5: v=mem_continue_calls; break;
        case 6: v=(uint32_t)fx_stopped; break;
        case 7: v=mem_events_drained; break;
        case 8: v=mem_last_flags; break;
        case 9: v=mem_thread_starts; break;
        default: v=mem_pump_exits; break; /* 10 */
    }
    pthread_mutex_unlock(&fx);
    return v;
}
