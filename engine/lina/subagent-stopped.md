{% if uncounted %}This subagent was stopped before it finished: the session did not confirm its last call in time.{% elif paused %}This subagent was paused before it finished: the session that started it is pausing, and may go on later.{% elif ranOut %}This subagent ran out of answers: a subagent may make {{answers}} model requests, and it used them all before it finished.{% else %}This subagent stopped before it finished: the subagents of this turn may make {{turnRequests}} model requests in all, and they are used up.{% endif %}
{% if sofar %}

What it wrote so far:
{{sofar}}
{% else %}

It wrote nothing before it stopped.
{% endif %}
