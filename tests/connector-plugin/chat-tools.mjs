import {randomUUID} from 'node:crypto';

// The chat Tools list: working connectors plus those whose sign-in stopped working, with a
// per-user on/off switch. Runs against the real backend and the local fixture vendor.
export async function runChatTools({call,check,sql,quote,server,request,admin,member,chat,connect,vendorFaults,vendorCalls}) {
  const list=async(id=member)=>(await call('GET','/mcp-servers?chat_tools=true',undefined,200,id)).json().servers;
  const entry=async(id=member,serverId=server.id)=>(await list(id)).find(value=>value.id===serverId);
  const memberRow=`"serverId"=${quote(server.id)} AND "userId"=${quote(member)}`;
  const reconnectSignals=text=>(text.match(/^event: mcp_reconnect_required$/gm)??[]).length;
  const hold=name=>{
    let reached,release;
    const waiting=new Promise(resolve=>{reached=resolve;});
    vendorFaults[name]={reached,released:new Promise(resolve=>{release=resolve;})};
    return {waiting:Promise.race([waiting,new Promise((_,reject)=>setTimeout(()=>reject(new Error(`${name} never reached`)),15000))]),release};
  };
  const tokens=()=>sql(`SELECT "accessToken"||'|'||coalesce("refreshToken",'')||'|'||"updatedAt" FROM mcp_connections WHERE ${memberRow}`);

  const working=await entry();
  check('the Tools list shows a working connector with its name, logo field, state and switch',
    [working.name,'icon' in working,working.connection_state,working.enabled_in_chat],['Fixture plugin',true,'connected',true]);
  const never=(await call('POST','/admin/mcp-servers',{...request,name:'Never connected fixture'},201)).json();
  check('a connector the user never connected is in the catalog but never in the Tools list',
    [Boolean((await call('GET','/mcp-servers',undefined,200,member)).json().servers.find(value=>value.id===never.id)),Boolean(await entry(member,never.id))],[true,false]);
  await call('PUT',`/admin/mcp-servers/${server.id}`,{enabled:false});
  check('a connector an admin disabled never appears',Boolean(await entry()),false);
  await call('PUT',`/admin/mcp-servers/${server.id}`,{enabled:true});
  await call('PUT',`/mcp-servers/${never.id}/chat-preference`,{enabled_in_chat:false},404,member);
  check('a connector the user never connected cannot be switched, so it starts switched on once connected',
    sql(`SELECT count(*) FROM user_connector_preferences WHERE "serverId"=${quote(never.id)}`),'0');
  await call('DELETE',`/admin/mcp-servers/${never.id}`,undefined,204);

  await call('PUT',`/mcp-servers/${server.id}/chat-preference`,{enabled_in_chat:false},401,null);
  await call('PUT',`/mcp-servers/${randomUUID()}/chat-preference`,{enabled_in_chat:false},404,member);
  await call('PUT',`/mcp-servers/${server.id}/chat-preference`,{enabled_in_chat:false,user_id:admin},422,member);
  const switched=(await call('PUT',`/mcp-servers/${server.id}/chat-preference`,{enabled_in_chat:false},200,member)).json();
  check('switching a connector off answers with the saved choice',switched,{server_id:server.id,enabled_in_chat:false});
  check('the choice is saved per user, so every device and new chat sees it',
    [(await entry(member)).enabled_in_chat,(await entry(admin)).enabled_in_chat,sql(`SELECT "enabledInChat" FROM user_connector_preferences WHERE ${memberRow}`)],[false,true,'f']);

  const tool=sql(`SELECT id FROM mcp_tools WHERE "serverId"=${quote(server.id)}`);
  const grant=randomUUID();
  await call('PUT',`/admin/mcp-servers/${server.id}`,{default_access:'admin_only'});
  try {
    await call('PUT',`/mcp-servers/${server.id}/chat-preference`,{enabled_in_chat:true},404,member);
    check('a server-level denial hides the connector and refuses its switch',Boolean(await entry()),false);
    sql(`UPDATE mcp_tools SET "inheritAccessFromServer"=false WHERE id=${quote(tool)};
      INSERT INTO mcp_access_policies(id,"targetType","toolId","accessType",permission,"userId","inheritDepartments","createdAt")
      VALUES (${quote(grant)},'tool',${quote(tool)},'user','full',${quote(member)},false,now())`);
    const toolOnly=await entry();
    const switchedOn=(await call('PUT',`/mcp-servers/${server.id}/chat-preference`,{enabled_in_chat:true},200,member)).json();
    check('a connector usable only through a tool grant is listed and can be switched',
      [toolOnly?.connection_state,switchedOn.enabled_in_chat,(await entry()).enabled_in_chat],['connected',true,true]);
    await call('PUT',`/mcp-servers/${server.id}/chat-preference`,{enabled_in_chat:false},200,member);
  } finally {
    sql(`DELETE FROM mcp_access_policies WHERE id=${quote(grant)}; UPDATE mcp_tools SET "inheritAccessFromServer"=true WHERE id=${quote(tool)}`);
    await call('PUT',`/admin/mcp-servers/${server.id}`,{default_access:'all_users'});
  }

  sql(`UPDATE mcp_connections SET "expiresAt"=now()-interval '1 minute' WHERE ${memberRow}`);
  vendorFaults.refresh=[503,{error:'temporarily_unavailable'}];
  const outage=await chat(member);
  vendorFaults.refresh=null;
  check('a provider outage during renewal keeps the connector working and asks for no sign-in',
    [reconnectSignals(outage),outage.includes('mcp_oauth_required'),(await entry()).connection_state,sql(`SELECT "refreshToken" IS NOT NULL FROM mcp_connections WHERE ${memberRow}`)],[0,false,'connected','t']);

  vendorFaults.echo=401;
  const rejected=await chat(member);
  vendorFaults.echo=200;
  check('a rejected access token with a refresh token renews instead of asking to sign in',
    [reconnectSignals(rejected),(await entry()).connection_state],[0,'connected']);
  await chat(member);
  check('the next use renews the sign-in automatically and the connector keeps working',
    [vendorCalls.at(-1),(await entry()).connection_state],['Bearer fixture-null','connected']);

  sql(`UPDATE mcp_connections SET "expiresAt"=now()-interval '1 minute' WHERE ${memberRow}`);
  vendorFaults.refresh=[400,{error:'invalid_grant',error_description:'Token has been expired or revoked.'}];
  const before=vendorCalls.length;
  const revoked=await chat(member);
  vendorFaults.refresh=null;
  const revokedEntry=await entry();
  check('access removed at the provider appears as needs-reconnect, keeping the switch',
    [revokedEntry.connection_state,revokedEntry.enabled_in_chat,vendorCalls.length-before],['needs_reconnect',false,0]);
  check('using it in chat sends the reconnect signal once, never the raw error',
    [reconnectSignals(revoked),revoked.includes('"server_id":"'+server.id+'"'),revoked.includes('Sign-in required'),revoked.includes('invalid_grant')],[1,true,true,false]);
  check('a broken sign-in keeps no token to retry with',sql(`SELECT ("accessToken" IS NULL)::text||("refreshToken" IS NULL)::text||connected::text FROM mcp_connections WHERE ${memberRow}`),'truetruetrue');

  await connect(member,'bob');
  check('a reconnected connector shows as working',(await entry()).connection_state,'connected');
  await chat(member);
  check('the reconnected sign-in is used',vendorCalls.at(-1),'Bearer fixture-bob');

  const lateRejection=hold('echoGate');
  vendorFaults.echo=401;
  const staleCall=chat(member);
  await lateRejection.waiting;
  vendorFaults.echo=200;
  await connect(member,'bob-again');
  const afterReconnect=tokens();
  lateRejection.release();
  const stale=await staleCall;
  check('a 401 for a token the user already replaced leaves the new sign-in untouched',
    [reconnectSignals(stale),tokens(),(await entry()).connection_state],[0,afterReconnect,'connected']);
  await chat(member);
  check('the replacement sign-in keeps working after the stale rejection',vendorCalls.at(-1),'Bearer fixture-bob-again');

  sql(`UPDATE mcp_connections SET "expiresAt"=now()-interval '1 minute' WHERE ${memberRow}`);
  const lateRefusal=hold('refreshGate');
  vendorFaults.refresh=[400,{error:'invalid_grant'}];
  const staleRefresh=chat(member);
  await lateRefusal.waiting;
  vendorFaults.refresh=null;
  // A newer sign-in is saved while the old refresh is still waiting on the provider.
  sql(`UPDATE mcp_connections SET "expiresAt"=now()+interval '1 hour',"updatedAt"=now()+interval '1 second' WHERE ${memberRow}`);
  const newer=tokens();
  lateRefusal.release();
  const refused=await staleRefresh;
  check('an invalid_grant for a sign-in replaced meanwhile clears nothing and asks for no reconnect',
    [reconnectSignals(refused),refused.includes('Connector unavailable, try again'),tokens(),(await entry()).connection_state],[0,true,newer,'connected']);

  sql(`UPDATE mcp_connections SET "refreshToken"=NULL WHERE ${memberRow}`);
  vendorFaults.echo=401;
  const noRefresh=await chat(member);
  vendorFaults.echo=200;
  check('a rejected token that cannot renew needs reconnecting at once',[reconnectSignals(noRefresh),(await entry()).connection_state],[1,'needs_reconnect']);
  await connect(member,'bob');

  await call('POST',`/mcp/connections/${server.id}/disconnect`,{},200,member);
  check('a connector the user disconnected never appears and forgets the switch',
    [Boolean(await entry()),sql(`SELECT count(*) FROM user_connector_preferences WHERE ${memberRow}`)],[false,'0']);
  await connect(member,'bob');
  check('a new connection starts switched on',[(await entry()).connection_state,(await entry()).enabled_in_chat],['connected',true]);

  const brokerId=randomUUID();
  const brokerRow=(status,connectedAt,grant='NULL')=>sql(`DELETE FROM connectors WHERE id=${quote(brokerId)};
    INSERT INTO connectors(id,"userId","connectorKey","catalogVersion","serverId",status,"encryptedGrant",scopes,"connectedAt","createdAt","updatedAt")
    VALUES (${quote(brokerId)},${quote(admin)},'fixture-connector','1.0.0',${quote(server.id)},${quote(status)},${grant},'[]'::jsonb,${connectedAt},now(),now())`);
  try {
    const states=[];
    // A disconnect clears connectedAt; a reconnect keeps it on the replacement until it signs in.
    for(const [status,connectedAt,grant] of [['connected','now()'],['failed','now()'],['expired','now()'],['revoked','NULL',"'retained'"],['failed','NULL'],['pending','NULL'],
      ['pending','now()'],['revoked','now()',"'retained'"]]) {
      brokerRow(status,connectedAt,grant);
      states.push((await entry(admin))?.connection_state ?? 'absent');
    }
    check('broker sign-ins: failed or expired after connecting need reconnect; a disconnect still finishing or an unfinished sign-in never appears',
      states.slice(0,6),['connected','needs_reconnect','needs_reconnect','absent','absent','absent']);
    check('a reconnect the user abandons, or whose old grant is still being revoked, still shows needs-reconnect',
      states.slice(6),['needs_reconnect','needs_reconnect']);
  } finally {
    sql(`DELETE FROM connectors WHERE id=${quote(brokerId)}`);
  }
}
